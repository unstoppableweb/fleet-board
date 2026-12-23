// The board activity panel (loaded lazily with its feed, `lazy.tsx`): the
// board's recent activity, newest first, with a kind filter and paging.
import { createEffect, createMemo, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import { errorCode } from "../api/client";
import type { ActivityKind, Agent, BoardSummary, EventEnvelope, ItemKind, Rpc, StatusCategory } from "../api/types";
import { describeEvent, withoutSubscriberPairs, type Described, type Part } from "../history";
import { ACTIVITY_FILTERS, ActivityFeed, eventItemId, itemLink } from "../store/activity";
import { ActivityActors } from "../store/activityActors";
import type { MenuItem } from "../ui/Menu";
import { MoreRows, Row, type PartContext } from "./Activity";
import { ActivityActor } from "./ActivityActor";
import { BoardActivityFilter, ProjectActivityFilter, toggleChoice } from "./ActivityFilters";
import { ago } from "./Inbox";
import { Markdown } from "./Markdown";
import { markdownText } from "../markdownText";
import { redactText } from "../safeLinks";
import { itemHash } from "../route";
import { allBoards } from "./BoardPicker";
import type { Access } from "../store/access";
import "./panelStyles";

const EXCERPT = 280;

/**
 * A plain-text excerpt of a Markdown body: the text the body shows once
 * rendered (`markdownText`, redacted as the renderer redacts it), not its
 * source, so a token the renderer hides is hidden here too.
 * Redacted again once flat, and before the cut, so the cut never splits a
 * token.
 */
function excerpt(body: string): string {
  const flat = redactText(markdownText(body).replace(/\s+/g, " ").trim());
  return flat.length > EXCERPT ? `${flat.slice(0, EXCERPT - 1)}…` : flat;
}

/** One entry of the board activity list: the item, the change and a comment or question excerpt. */
function ActivityEntry(p: {
  event: EventEnvelope;
  feed: ActivityFeed;
  actors: ActivityActors;
  /** Read to track the feed's changes. */
  track: () => void;
  describe: (event: EventEnvelope) => Described;
  ctx: PartContext;
  boardId: string;
  slug: () => string;
  board?: () => BoardSummary | undefined;
  now: () => number;
}): JSX.Element {
  const described = createMemo(() => p.describe(p.event));
  const id = eventItemId(p.event);
  const info = () => {
    p.track();
    return id === undefined ? undefined : p.feed.item(id);
  };
  const canRetry = () => p.board && id && !info() && p.feed.lookupFailed(id);
  const link = createMemo(() => {
    const found = info();
    if (found === undefined || found.gone) return;
    if (!p.board) return itemLink(found, p.boardId, p.slug());
    if (found.board === undefined) return;
    const slug = found.slug ?? (found.board === p.boardId ? p.slug() : p.ctx.boardSlug?.(found.board));
    return {
      href: itemHash(found.board, found.kind, found.number),
      label: `${found.board !== p.boardId ? slug ?? "" : ""}#${found.number} ${found.title}`,
    };
  });
  createEffect(() => {
    if (id !== undefined && info() === undefined) p.feed.resolve(id);
  });
  return (
    <li class="history-entry activity-entry" data-testid="activity-entry" data-kind={p.event.kind} data-seq={p.event.seq} data-item={id} data-scope={id === undefined ? "board" : "item"}>
      <div class="activity-item">
        <Show when={p.board}>
          <span class="board-chip" data-testid="board-chip" title={redactText(p.board?.()?.name ?? "")}>
            {redactText(p.board?.()?.slug ?? "Board")}
          </span>
        </Show>
        <Show when={id !== undefined} fallback={<span data-testid="activity-board">the board</span>}>
          <Show when={link()} fallback={<span class="muted">{info()?.gone ? "a deleted item" : "an item"}</span>}>
            {(target) => <a href={target().href} data-testid="activity-item">{redactText(target().label)}</a>}
          </Show>
          <Show when={canRetry()}>
            <button type="button" class="tool" onClick={() => id && p.feed.resolve(id, true)}>Retry</button>
          </Show>
        </Show>
        <span class="spacer" />
        <time dateTime={new Date(p.event.at).toISOString()}>{ago(p.event.at, p.now())}</time>
      </div>
      <div class="history-line">
        <Show when={!described().actorless}>
          <ActivityActor event={p.event} actors={p.actors} />{" "}
        </Show>
        <span class="history-text">
          <Row parts={described().rows[0] ?? []} ctx={p.ctx} />
        </span>
      </div>
      <MoreRows described={described()} ctx={p.ctx} />
      <Show when={described().comment}>
        {(comment) => (
          <p class="activity-comment" data-testid="activity-comment">
            {excerpt(comment().body)}
          </p>
        )}
      </Show>
      {/* A wait's question, excerpted like a comment's body: a text node. */}
      <Show when={described().question}>
        {(question) => (
          <p class="activity-comment" data-testid="activity-question">
            {excerpt(question())}
          </p>
        )}
      </Show>
      <Show when={described().message}>{(message) => <Markdown text={message()} class="history-message" testid="history-message" />}</Show>
    </li>
  );
}

/**
 * The board's recent activity (`activity`), newest first, with a kind
 * filter and "Older" paging; live from the board stream, read again after
 * a board reload. Same placement as the inbox and instructions panels.
 */
export type ActivityPanelProps = {
  rpc: Rpc;
  access: Access;
  agents?: () => readonly Agent[] | undefined;
  viewer?: Agent | null;
  close: () => void;
  features?: readonly string[];
  attachments?: boolean;
} & ({ mine: true } | {
  mine?: false;
  /** The board's `brd_…` id. */
  boardId: string;
  slug: () => string;
  /** The board view's kind (links to related items stay in it). */
  kind: ItemKind;
  status: (id: string) => { name: string; category: StatusCategory } | undefined;
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  onReload: (fn: () => void) => () => void;
  onUnauthorized: () => void;
  /** Other boards' slugs (links to related tasks there). */
  boardSlug?: (board: string) => string | undefined;
});

export function BoardActivityPanel(props: ActivityPanelProps): JSX.Element {
  const mine = props.mine === true;
  const title = mine ? "My Activity" : "Activity";
  const feed = new ActivityFeed(props.rpc, props.mine ? { mine: true, resolveRefs: props.features?.includes("item.resolve_refs") } : props.boardId);
  const knownAgents = createMemo(() => new Map(props.agents?.()?.map((agent) => [agent.id, agent])));
  const actors = new ActivityActors(props.rpc, (id) => knownAgents().get(id) ?? (props.viewer?.id === id ? props.viewer : undefined));
  onCleanup(() => actors.dispose());
  const filters = ACTIVITY_FILTERS.filter((filter) => filter.kind !== "attachments"
    || (mine ? props.features?.includes("attachments") : props.attachments));
  const [tick, setTick] = createSignal(0, { equals: false });
  const [now, setNow] = createSignal(Date.now());
  const track = (): void => void tick();
  const offFeed = feed.subscribe(() => setTick(0));
  const offTap = props.mine ? undefined : props.tap((event) => feed.applyEvent(event));
  const offReload = props.mine ? undefined : props.onReload(() => void feed.reload());
  const [boards, setBoards] = createSignal(new Map<string, BoardSummary>());
  const [boardsError, setBoardsError] = createSignal(false);
  const [selectedBoards, setSelectedBoards] = createSignal<readonly string[]>([]);
  const [selectedProjects, setSelectedProjects] = createSignal<readonly string[]>([]);
  const projectLabels = new Map<string, MenuItem>();
  const [projectMount, setProjectMount] = createSignal(1);
  const resetProjects = (): void => { setProjectMount((mount) => mount + 1); };
  const changeScope = (boards: readonly string[], projects: readonly string[], kinds?: readonly ActivityKind[]): void => {
    for (const id of projectLabels.keys()) if (!projects.includes(id)) projectLabels.delete(id);
    setSelectedBoards(boards);
    setSelectedProjects(projects);
    void feed.setFilters(boards, projects, kinds);
  };
  let pending: AbortController | undefined;
  /** The boards last read, also while the list is hidden: the access to one missing from the next read ended. */
  let listed: readonly string[] = [];
  const readBoards = async (): Promise<void> => {
    if (pending) return;
    pending = new AbortController();
    const { signal } = pending;
    try {
      const list = await allBoards(props, signal);
      if (signal.aborted) return;
      const next = new Map(list.map((board) => [board.id, board]));
      const lost = new Set(listed.filter((id) => !next.has(id)));
      listed = [...next.keys()];
      setBoards(next);
      setBoardsError(false);
      if (lost.size) {
        const projects = selectedProjects().filter((id) => !lost.has(projectLabels.get(id)?.data?.board ?? ""));
        changeScope(selectedBoards(), projects);
        resetProjects();
      }
    } catch {
      if (!signal.aborted) setBoardsError(true);
    } finally {
      if (pending?.signal === signal) pending = undefined;
    }
  };
  onCleanup(props.access.onEnd((ended) => {
    // The feed drops its events and references and reads them again.
    if (!mine) return void feed.reload();
    pending?.abort();
    pending = undefined;
    let projects = selectedProjects();
    let shown: [string, BoardSummary][] = [];
    if (ended === undefined) {
      // Which access ended is unknown: every board name and project title is not shown before a new read.
      for (const item of projectLabels.values()) item.label = "Selected project";
    } else {
      projects = projects.filter((id) => projectLabels.get(id)?.data?.board !== ended);
      shown = [...boards()].filter(([id]) => id !== ended);
    }
    setBoards(new Map(shown));
    changeScope(selectedBoards(), projects);
    resetProjects();
    void readBoards();
  }));
  let focusSeq: string | undefined;
  if (mine) {
    const refresh = (): void => {
      const row = document.activeElement?.closest<HTMLElement>("[data-seq]");
      focusSeq = row && body?.contains(row) ? row.dataset.seq : undefined;
      if (focusSeq) closeButton?.focus();
      void feed.reload();
      void readBoards();
    };
    window.addEventListener("focus", refresh);
    const grants = props.features?.includes("board.join_requires_grant") ? setInterval(readBoards, 15_000) : undefined;
    void readBoards();
    onCleanup(() => {
      window.removeEventListener("focus", refresh);
      if (grants !== undefined) clearInterval(grants);
      pending?.abort();
    });
  }
  const timer = setInterval(() => setNow(Date.now()), 30_000);
  onCleanup(() => {
    offFeed();
    offTap?.();
    offReload?.();
    clearInterval(timer);
    feed.dispose();
  });
  void feed.load();
  createEffect(() => {
    track();
    const code = errorCode(feed.error);
    if (!props.mine && code === "unauthorized") props.onUnauthorized();
    if (mine && (code === "not_found" || code === "forbidden" || code === "invalid_request")) resetProjects();
  });

  const items = (): EventEnvelope[] => {
    track();
    // A subscription with its level shows once (its write's `subscribers_changed` is left out).
    return withoutSubscriberPairs(feed.items);
  };
  const kinds = (): readonly ActivityKind[] => {
    track();
    return feed.kinds;
  };
  const filtered = () => kinds().length + selectedBoards().length + selectedProjects().length > 0;
  const emptyText = (): string => {
    track();
    if (feed.restarting) return "Reloading activity…";
    if (!feed.loaded) return "Loading…";
    if (mine && feed.more) return "No matches on this page.";
    return mine && filtered() ? "No matching activity." : "No activity yet.";
  };
  const slugOf = (id: string): string | undefined => boards().get(id)?.slug;
  const entry = (event: EventEnvelope): JSX.Element => {
    const boardId = props.mine ? event.board ?? "" : props.boardId;
    const slug = props.mine ? () => slugOf(boardId) ?? "" : props.slug;
    const ctx: PartContext = { slug, boardId: () => boardId, boardSlug: props.mine ? slugOf : props.boardSlug };
    const describe = (): Described => {
      if (!props.mine) return describeEvent(event, { status: props.status }, props.kind);
      const kind = eventItemId(event)?.startsWith("prj_") ? "project" : "task";
      const result = describeEvent(event, { status: () => undefined }, kind);
      return {
        ...result,
        rows: result.rows.map((row) => row.map<Part>((part) => {
          if (part.t === "item") return { t: "text", text: `${part.slug ?? ""}#${part.number} ${part.title}` };
          if (part.t === "ref") return { t: "text", text: part.slug ? `${part.slug}#${part.number}` : "a board" };
          return part;
        })),
      };
    };
    return <ActivityEntry event={event} feed={feed} actors={actors} track={track} describe={describe} ctx={ctx}
      boardId={boardId} slug={slug} now={now} board={mine ? () => boards().get(boardId) : undefined} />;
  };
  const trigger = (): HTMLElement | undefined => {
    return (mine ? ["signed-in", "nav-open"] : ["activity-toggle", "topbar-more"])
      .map((id) => document.querySelector<HTMLElement>(`[data-testid=${id}]`))
      .find((el) => el?.getClientRects().length) ?? undefined;
  };
  const close = (): void => {
    props.close();
    trigger()?.focus();
  };
  let closeButton: HTMLButtonElement | undefined;
  let body: HTMLDivElement | undefined;
  onMount(() => {
    const active = document.activeElement;
    if (active === document.body || active === trigger()) closeButton?.focus();
  });
  createEffect(() => {
    track();
    if (!feed.loaded && body) body.scrollTop = 0;
    if (focusSeq && feed.loaded) {
      const row = body?.querySelector(`[data-seq="${focusSeq}"]`);
      if (document.activeElement === closeButton) row?.querySelector<HTMLElement>(".activity-item a")?.focus();
      if (!row || document.activeElement !== closeButton) focusSeq = undefined;
    }
  });
  const errorText = (): string => {
    track();
    if (mine) {
      switch (errorCode(feed.error)) {
        case "not_found": return "A filter is unavailable.";
        case "invalid_request": return "Change the filters and try again.";
        case "forbidden": return "My Activity is unavailable.";
      }
    }
    return "Could not load the activity.";
  };

  return (
    <aside class="panel" id="activity-panel" data-testid="activity-panel" aria-labelledby="activity-title" onKeyDown={(e) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      e.preventDefault();
      e.stopPropagation();
      close();
    }}>
      <header class="panel-head">
        <h2 id="activity-title">{title}</h2>
        <span class="spacer" />
        <button ref={closeButton} type="button" class="tool" aria-label={`Close ${title.toLowerCase()}`} data-testid="activity-close" onClick={close}>
          Close
        </button>
      </header>
      <div class="activity-filters" role="group" aria-label="Show" data-testid="activity-filters">
        <button type="button" class="filter-chip" data-testid="activity-filter" data-kind="all" aria-pressed={kinds().length === 0} onClick={() => void feed.setKinds([])}>
          All
        </button>
        <For each={filters.filter((filter) => filter.feature === undefined || (props.features ?? []).includes(filter.feature))}>
          {(filter) => (
            <button type="button" class="filter-chip" data-testid="activity-filter" data-kind={filter.kind} aria-pressed={kinds().includes(filter.kind)} onClick={() => void feed.setKinds(toggleChoice(feed.kinds, filter.kind))}>
              {filter.label}
            </button>
          )}
        </For>
      </div>
      <Show when={mine}>
        <div class="activity-filters" role="group" aria-label="Scope">
          <BoardActivityFilter boards={boards()} selected={selectedBoards()} change={(ids) => changeScope(ids, selectedProjects())} />
          <Show when={projectMount()} keyed>
            {(_mount) => <ProjectActivityFilter rpc={props.rpc} features={props.features} boards={boards()}
              labels={projectLabels} selected={selectedProjects()}
              change={(ids) => changeScope(selectedBoards(), ids)} />}
          </Show>
          <button type="button" class="filter-chip" disabled={!filtered()} onClick={() => changeScope([], [], [])}>
            Clear filters
          </button>
          <Show when={boardsError()}>
            <p class="notice error page-error" role="alert" data-testid="activity-boards-error">
              <span>Could not load boards.</span>
              <button type="button" class="tool" data-testid="activity-boards-retry" onClick={readBoards}>Retry</button>
            </p>
          </Show>
        </div>
      </Show>
      <div ref={body} class="panel-body" data-testid="activity-body" data-loaded={(track(), feed.loaded) ? "true" : "false"}>
        <Show
          when={items().length > 0}
          fallback={
            <Show when={(track(), feed.error === null)}>
              <p class="muted" data-testid="activity-empty">{emptyText()}</p>
            </Show>
          }
        >
          <ol class="history activity-list" data-testid="activity-list">
            <For each={items()}>{entry}</For>
          </ol>
        </Show>
        <Show
          when={(track(), feed.error !== null)}
          fallback={
            <Show when={(track(), feed.more)}>
              <button type="button" class="tool more" data-testid="activity-more" disabled={(track(), feed.loading)} onClick={() => void feed.loadMore()}>
                {(track(), feed.loading) ? "Loading…" : "Older"}
              </button>
            </Show>
          }
        >
          <p class="notice error page-error" role="alert" data-testid="activity-error">
            <span>{errorText()}</span>
            <button type="button" class="tool" data-testid="activity-error-retry" disabled={(track(), feed.loading)} onClick={() => void feed.retry()}>
              Retry
            </button>
          </p>
        </Show>
      </div>
    </aside>
  );
}

export default BoardActivityPanel;
