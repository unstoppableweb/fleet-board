import { createMemo, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import { isApiError } from "../api/client";
import type { ItemCard, PageToken, Rpc, Status } from "../api/types";
import { itemHash } from "../route";
import type { FindMemory } from "./FindPr";
import { rememberUntilEnd } from "./findMemory";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import { StatusGlyph } from "../ui/StatusGlyph";
import "../styles/find-pr-menu.css";

const FIND_PAGE = 50;

interface BoardNames {
  slug: string;
  statuses: Map<string, Status>;
}

interface BoardRead {
  names: BoardNames | null;
  ok: boolean;
}

interface FindRow {
  slug: string;
  number: number;
  title: string;
  status: string;
  category: Status["category"] | "duplicate";
  color?: string;
}

export type FindState =
  | { phase: "idle" }
  | { phase: "loading" }
  | { phase: "error"; message: string }
  | { phase: "done"; rows: FindRow[]; next?: PageToken; selector: { pull_request: string } | { repo: string } };

/**
 * `find_items` across every board by a reference (either form) or
 * `owner/repo`, listing the status, reference, and title. Each result opens that
 * item's detail panel on its board. Only the latest search's answers apply.
 */
export function FindPrMenu(props: { rpc: Rpc; onUnauthorized: () => void; close: () => void; memory?: FindMemory }): JSX.Element {
  const memory = props.memory;
  const [query, setQuery] = createSignal(memory?.query ?? "");
  const [state, setState] = createSignal<FindState>(memory?.state ?? { phase: "idle" });
  const [paging, setPaging] = createSignal(false);
  const boards = new Map<string, Promise<BoardRead>>();
  let abort = new AbortController();
  // The results join several reads: an access end closes the menu, which drops them and aborts the reads.
  onCleanup(props.rpc.access!.onEnd(() => props.close()));
  let field: HTMLInputElement | undefined;
  const remember = memory && rememberUntilEnd(memory, props.rpc.access!);
  onCleanup(() => {
    abort.abort();
    if (!memory) return;
    memory.query = query();
    remember?.(state());
  });

  onMount(() => field?.focus());

  const rowsOf = async (items: readonly ItemCard[], signal: AbortSignal): Promise<FindRow[]> => {
    const fresh = new Map<string, Promise<BoardRead>>();
    const readBoard = (id: string): Promise<BoardRead> => {
      const prior = boards.get(id);
      const found = props.rpc("get_board", { board: id }, signal).then(
        (info) => ({
          names: { slug: info.board.slug, statuses: new Map(info.task_statuses.map((s) => [s.id, s])) },
          ok: true,
        }),
        async () => ({ names: (await prior?.catch(() => null))?.names ?? null, ok: false }),
      );
      fresh.set(id, found);
      boards.set(id, found);
      return found;
    };
    const displayStatus = (item: ItemCard, { names, ok }: BoardRead, fromPage: boolean): Status | undefined => {
      const status = names?.statuses.get(item.status_id);
      // A successful read for this page comes after the card snapshot.
      if (fromPage && ok) return status;
      return item.status_category && status?.category !== item.status_category ? undefined : status;
    };
    const groups = new Map<string, ItemCard[]>();
    for (const item of items) {
      const group = groups.get(item.board_id);
      if (group) group.push(item);
      else groups.set(item.board_id, [item]);
    }
    const byBoard = new Map(await Promise.all(
      Array.from(groups, async ([id, group]) => {
        const cached = boards.get(id) ?? readBoard(id);
        let read = await cached;
        let fromPage = cached === fresh.get(id);
        if (!signal.aborted && !fromPage && group.some((item) => !displayStatus(item, read, false))) {
          read = await readBoard(id);
          fromPage = true;
        }
        return [id, { read, fromPage }] as const;
      }),
    ));
    return items.map((item) => {
      const board = byBoard.get(item.board_id);
      const display = board && displayStatus(item, board.read, board.fromPage);
      return {
        slug: board?.read.names?.slug ?? item.board_id,
        number: item.number,
        title: item.title,
        status: display?.name ?? "…",
        category: display?.role === "duplicate" ? "duplicate" : display?.category ?? item.status_category ?? "unknown",
        color: display?.color,
      };
    });
  };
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
    abort.abort();
    boards.clear();
    abort = new AbortController();
    const { signal } = abort;
    setPaging(false);
    setState({ phase: "loading" });
    props
      .rpc("find_items", { ...selector, limit: FIND_PAGE }, signal)
      .then(async (page) => {
        if (signal.aborted) return;
        const rows = await rowsOf(page.items, signal);
        if (!signal.aborted) setState({ phase: "done", rows, selector, ...(page.next ? { next: page.next } : {}) });
      })
      .catch((error: unknown) => {
        if (!signal.aborted) failed(error);
      });
  };
  const more = (): void => {
    const current = state();
    if (current.phase !== "done" || current.next === undefined || paging()) return;
    const { signal } = abort;
    setPaging(true);
    props
      .rpc("find_items", { ...current.selector, limit: FIND_PAGE, after: current.next }, signal)
      .then(async (page) => {
        if (signal.aborted) return;
        const rows = await rowsOf(page.items, signal);
        if (signal.aborted) return;
        const { next: _old, ...rest } = current;
        setState({ ...rest, rows: [...current.rows, ...rows], ...(page.next ? { next: page.next } : {}) });
      })
      .catch((error: unknown) => {
        if (!signal.aborted) failed(error);
      })
      .finally(() => {
        if (!signal.aborted) setPaging(false);
      });
  };
  const done = () => {
    const current = state();
    return current.phase === "done" ? current : null;
  };

  return (
    <>
      <form class="find-pr-form" onSubmit={search}>
        <input
          ref={(el) => (field = el)}
          type="text"
          data-testid="find-pr-input"
          aria-label="Pull request or repository"
          placeholder="owner/repo#123 or owner/repo"
          maxLength={2048}
          value={query()}
          onInput={(e) => setQuery(e.currentTarget.value)}
        />
        <Button type="submit" variant="secondary" size="sm" testid="find-pr-submit" disabled={query().trim() === "" || state().phase === "loading"}>
          Find
        </Button>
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
                {({ slug, number, title, status, category, color }) => {
                  const href = itemHash(slug, "task", number);
                  const suffix = `#${number}`;
                  const ref = slug + suffix;
                  const statusText = createMemo(() => redactText(status));
                  const titleText = createMemo(() => redactText(title));
                  return (
                    <li>
                      <a href={href} data-testid="find-pr-result" data-ref={ref} onClick={props.close}>
                        <StatusGlyph category={category} color={color} />
                        <span class="find-status" title={statusText()}>{statusText()}</span>{" "}
                        <span class="find-ref" title={ref}><span>{slug}</span><span>{suffix}</span></span>{" "}
                        <span class="find-title" title={titleText()}>{titleText()}</span>
                      </a>
                    </li>
                  );
                }}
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
