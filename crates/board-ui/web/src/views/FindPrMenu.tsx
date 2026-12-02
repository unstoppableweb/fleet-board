// The header's "Find PR" menu: the search form and its results. Its own
// chunk, loaded the first time the menu opens; the toggle stays in the first
// load (`PullRequests.tsx`, `FindPr`).
import { createEffect, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import { isApiError } from "../api/client";
import type { ItemCard, PageToken, Rpc } from "../api/types";
import { itemHash } from "../route";
import type { FindMemory } from "./PullRequests";
import { redactText } from "../safeLinks";
import "../styles/find-pr-menu.css";

const FIND_PAGE = 50;

interface BoardNames {
  slug: string;
  statuses: Map<string, string>;
}

interface FindRow {
  key: string;
  slug: string;
  number: number;
  title: string;
  status: string;
}

export type FindState =
  | { phase: "idle" }
  | { phase: "loading" }
  | { phase: "error"; message: string }
  | { phase: "done"; rows: FindRow[]; next?: PageToken; selector: { pull_request: string } | { repo: string } };

/**
 * `find_items` across every board by a reference (either form) or
 * `owner/repo`, listing `board#n Title [Status]`; each result opens that
 * item's detail panel on its board. Only the latest search's answers apply.
 */
export function FindPrMenu(props: { rpc: Rpc; onUnauthorized: () => void; close: () => void; memory: FindMemory }): JSX.Element {
  // Kept by the toggle while the menu is closed, so it reopens as it was.
  const [query, setQuery] = createSignal(props.memory.query);
  const [state, setState] = createSignal<FindState>(props.memory.state);
  const [paging, setPaging] = createSignal(false);
  const boards = new Map<string, Promise<BoardNames | null>>();
  const abort = new AbortController();
  let request = 0;
  let field: HTMLInputElement | undefined;
  onCleanup(() => {
    abort.abort();
    // A search cut off by closing reopens on the form, not on "Searching…".
    if (state().phase === "loading") props.memory.state = { phase: "idle" };
  });

  onMount(() => field?.focus());
  createEffect(() => {
    props.memory.query = query();
    props.memory.state = state();
  });

  const boardNames = (id: string): Promise<BoardNames | null> => {
    let found = boards.get(id);
    if (!found) {
      found = props.rpc("get_board", { board: id }, abort.signal).then(
        (info) => ({ slug: info.board.slug, statuses: new Map(info.task_statuses.map((s) => [s.id, s.name])) }),
        () => null,
      );
      boards.set(id, found);
    }
    return found;
  };
  const rowsOf = async (items: readonly ItemCard[]): Promise<FindRow[]> =>
    Promise.all(
      items.map(async (item) => {
        const names = await boardNames(item.board_id);
        return {
          key: `${item.board_id}#${item.number}`,
          slug: names?.slug ?? item.board_id,
          number: item.number,
          title: item.title,
          status: names?.statuses.get(item.status_id) ?? "…",
        };
      }),
    );
  const failed = (error: unknown): void => {
    if (isApiError(error) && error.code === "unauthorized") return props.onUnauthorized();
    setState({ phase: "error", message: error instanceof Error ? error.message : "the search failed" });
  };

  const search = (e: SubmitEvent): void => {
    e.preventDefault();
    const text = query().trim();
    if (text === "") return;
    // The daemon validates: a reference (either form) or a repository.
    const selector = text.includes("#") || text.includes("://") ? { pull_request: text } : { repo: text };
    const mine = ++request;
    setState({ phase: "loading" });
    props
      .rpc("find_items", { ...selector, limit: FIND_PAGE }, abort.signal)
      .then(async (page) => {
        const rows = await rowsOf(page.items);
        if (mine === request) setState({ phase: "done", rows, selector, ...(page.next ? { next: page.next } : {}) });
      })
      .catch((error: unknown) => {
        if (mine === request) failed(error);
      });
  };
  const more = (): void => {
    const current = state();
    if (current.phase !== "done" || current.next === undefined || paging()) return;
    const mine = request;
    setPaging(true);
    props
      .rpc("find_items", { ...current.selector, limit: FIND_PAGE, after: current.next }, abort.signal)
      .then(async (page) => {
        const rows = await rowsOf(page.items);
        if (mine !== request) return;
        const { next: _old, ...rest } = current;
        setState({ ...rest, rows: [...current.rows, ...rows], ...(page.next ? { next: page.next } : {}) });
      })
      .catch((error: unknown) => {
        if (mine === request) failed(error);
      })
      .finally(() => setPaging(false));
  };
  const done = () => {
    const current = state();
    return current.phase === "done" ? current : null;
  };

  return (
    <>
      <form class="find-pr-form" onSubmit={search}>
        <input
          ref={field}
          type="text"
          data-testid="find-pr-input"
          aria-label="Pull request or repository"
          placeholder="owner/repo#123 or owner/repo"
          maxLength={2048}
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
        <button type="submit" class="primary" data-testid="find-pr-submit" disabled={query().trim() === "" || state().phase === "loading"}>
          Find
        </button>
      </form>
      <Show when={state().phase === "loading"}>
        <p class="muted">Searching…</p>
      </Show>
      <Show when={state().phase === "error" ? (state() as { message: string }).message : null}>
        {(message) => (
          <p class="notice error" role="alert" data-testid="find-pr-error">
            {message()}
          </p>
        )}
      </Show>
      <Show when={done()}>
        {(result) => (
          <Show when={result().rows.length > 0} fallback={<p class="muted" data-testid="find-pr-empty">No tasks reference it.</p>}>
            <ul class="find-pr-results" data-testid="find-pr-results">
              <For each={result().rows}>
                {(row) => (
                  <li>
                    <a
                      href={itemHash(row.slug, "task", row.number)}
                      data-testid="find-pr-result"
                      data-ref={`${row.slug}#${row.number}`}
                      onClick={() => props.close()}
                    >
                      <span class="find-ref">
                        {row.slug}#{row.number}
                      </span>{" "}
                      <span class="find-title">{redactText(row.title)}</span> <span class="find-status">[{redactText(row.status)}]</span>
                    </a>
                  </li>
                )}
              </For>
            </ul>
            <Show when={result().next !== undefined}>
              <button type="button" class="tool more" data-testid="find-pr-more" disabled={paging()} onClick={more}>
                {paging() ? "Loading…" : "More"}
              </button>
            </Show>
          </Show>
        )}
      </Show>
    </>
  );
}
