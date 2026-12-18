import { For, Show, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import { boardResource } from "./allBoards";
import "../styles/picker.css";
import { allowsBoardSelfJoin } from "../features";
import { boardHash } from "../route";
import { redactText } from "../safeLinks";
import type { InboxUi } from "./Inbox";
import type { Identity } from "../session";
import { Topbar } from "./Topbar";

export function BoardPicker(props: { client: ApiClient; identity: Identity; inbox: InboxUi | null; onUnauthorized: () => void }): JSX.Element {
  const [boards] = boardResource(props);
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
          <Show when={boards()} keyed fallback={<p class="muted">Loading…</p>}>
            {(list) => list.length ? (
              <ul class="picker-list">
                <li>
                  <a class="board-item" href="#/unified" data-testid="unified-entry">
                    <span class="board-item-name">Unified</span>
                    <span class="board-item-desc">Every board's tasks in one view</span>
                  </a>
                </li>
                <For each={list}>
                  {(board) => (
                    <li>
                      <a class="board-item" href={boardHash(board.slug, "task")} data-slug={board.slug}>
                        <span class="board-item-name" title={redactText(board.name)}>
                          {redactText(board.name)}
                        </span>
                        <span class="board-item-slug" title={board.slug}>
                          {board.slug}
                        </span>
                        <Show when={board.description}>
                          <span class="board-item-desc">{redactText(board.description ?? "")}</span>
                        </Show>
                      </a>
                    </li>
                  )}
                </For>
              </ul>
            ) : (
              <p class="muted">
                <Show when={allowsBoardSelfJoin(props.client.manifest?.features)} fallback="You don’t have access to any boards. Ask a board administrator for access.">
                  No boards yet. Create one with <code>board board create &lt;slug&gt;</code>.
                </Show>
              </p>
            )}
          </Show>
        </Show>
      </main>
    </div>
  );
}
