// A project's page (the item panel's page layout for a project; a lazy
// chunk of its own): the Overview, Activity and Tasks tabs, the tab in the
// address (`…/projects/i/<n>/activity`, `/tasks`). Overview is the item's
// page body with two gutter sections, Progress (counts and a burndown) and
// Assignees; Activity is the project's and its tasks' activity by month,
// over the item's comment box; Tasks is the project's tasks by status. The
// tasks are read once (`list_items { project }`, at most `PROGRESS_CAP`) and
// again after a change to one of them, as the Sub-tasks block does.
//
// Everything project-only lives here, so the item panel (a typical task
// open) carries only the loader and its two slots: the page body is built
// by the panel (`grid`, with this chunk's sections at the end of its
// gutter), and the panel's Activity section is shown in the Activity tab
// after the project's feed, with only its comment box visible
// (project-page.css).
import { createEffect, createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import type { EventEnvelope, ItemCard, Label, Status, StatusCategory } from "../api/types";
import { setHash } from "../egress";
import { describeEvent, withoutSubscriberPairs, type Described } from "../history";
import { hashQuery, itemHash, parseRoute, withQuery } from "../route";
import { redactText } from "../safeLinks";
import { ActivityFeed, eventItemId, mergeFeeds } from "../store/activity";
import { dateDay, daySeries, ownerCounts, PROGRESS_CAP, progressCounts, type DayPoint, type ProgressTask } from "../store/progress";
import { Button } from "../ui/Button";
import { Tabs, tabIds, type Tab } from "../ui/Tabs";
import type { PartContext } from "./Activity";
import { ActivityEntry } from "./BoardActivity";
import { minuteNow } from "./clock";
import { GroupedRows, type RowGroup } from "./GroupedRows";
import type { ItemPanelProps } from "./ItemPanel";
import "../styles/project-page.css";

export interface ProjectPageProps {
  /** The item panel's props (the board, the stream, the labels). */
  panel: ItemPanelProps;
  project: () => ItemCard;
  /** The board's statuses (both kinds, in board order); empty until read. */
  statuses: () => readonly Status[];
  /** Builds the item panel's page body (a new `.page-grid` each call), with `extra` at the end of its gutter: the Overview. */
  grid: (extra: JSX.Element) => JSX.Element;
  /** The item panel's Activity section (its comment box), shown in the Activity tab. */
  activity: JSX.Element;
}

const TABS: readonly Tab[] = [
  { id: "overview", label: "Overview" },
  { id: "activity", label: "Activity" },
  { id: "tasks", label: "Tasks" },
];
const TABS_ID = "project-tabs";

/** Tasks per `list_items` page. */
const PAGE = 500;
/** Events that can change a task row, or which tasks are the project's. */
const TASK_EVENTS = new Set(["item_created", "item_updated", "owner_changed", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed"]);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

const dayText = (at: number): string => new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });

export function ProjectPage(p: ProjectPageProps): JSX.Element {
  const props = p.panel;
  const projectId = (): string => p.project().id;
  const label = (id: string): Label | undefined => {
    props.labelsTick();
    return props.label(id);
  };

  // ---- The tab, in the address -----------------------------------------
  const tabOf = (): string => parseRoute(location.hash)?.tab ?? "overview";
  const [tab, setTab] = createSignal(tabOf());
  const onHash = (): void => void setTab(tabOf());
  window.addEventListener("hashchange", onHash);
  onCleanup(() => window.removeEventListener("hashchange", onHash));
  // A new history entry per tab (Back returns to the last one); the search stays.
  // The tab's address: the project's own for Overview, else `…/activity` or `…/tasks` (route.ts parses it).
  const choose = (id: string): void => setHash(withQuery(`${itemHash(props.slug(), "project", props.number)}${id === "overview" ? "" : `/${id}`}`, hashQuery(location.hash)));

  // ---- The project's tasks ---------------------------------------------
  const [tasks, setTasks] = createSignal<ItemCard[]>([]);
  const [loaded, setLoaded] = createSignal(false);
  const [capped, setCapped] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let alive = true;
  onCleanup(() => (alive = false));
  let reading = 0;
  const read = async (): Promise<void> => {
    const ticket = (reading += 1);
    try {
      const found: ItemCard[] = [];
      let after: string | undefined;
      let more = false;
      while (found.length < PROGRESS_CAP) {
        const page = await props.rpc("list_items", { board: props.boardId, kind: "task", project: projectId(), limit: Math.min(PAGE, PROGRESS_CAP - found.length), ...(after === undefined ? {} : { after }) });
        found.push(...page.items);
        more = page.next !== undefined;
        if (!more) break;
        after = page.next;
      }
      if (!alive || ticket !== reading) return;
      setTasks(found);
      setCapped(more);
      setFailed(false);
      setLoaded(true);
    } catch {
      if (!alive || ticket !== reading) return;
      setFailed(true);
      setLoaded(true);
    }
  };
  void read();
  const taskIds = createMemo(() => new Set(tasks().map((task) => task.id)));
  /** An event about the project or one of its tasks (now, or before the change). */
  const ours = (event: EventEnvelope): boolean => {
    const id = eventItemId(event);
    const card = isRecord(event.data) && isRecord(event.data.item) ? event.data.item : null;
    return id === projectId() || card?.project_id === projectId() || (id !== undefined && taskIds().has(id));
  };
  // One read per burst of events (a bulk move touches many tasks).
  let soon: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(soon));

  // ---- The Activity tab's feeds (read the first time the tab shows) ------
  // `activity { project }` holds the tasks' events only, so the project's own (its comments) come
  // from `activity { item }`; the two page on their own and show as one list (`mergeFeeds`).
  const tasksFeed = new ActivityFeed(props.rpc, props.boardId, { project: projectId() });
  const itemFeed = new ActivityFeed(props.rpc, props.boardId, { item: projectId() });
  const feeds = [tasksFeed, itemFeed];
  /** The feed that holds an event (and learned the names of the item it is about). */
  const feedOf = (event: EventEnvelope): ActivityFeed => (eventItemId(event) === projectId() ? itemFeed : tasksFeed);
  const [tick, setTick] = createSignal(0, { equals: false });
  const track = (): void => void tick();
  for (const feed of feeds) {
    onCleanup(feed.subscribe(() => setTick(0)));
    onCleanup(() => feed.dispose());
  }
  let feedStarted = false;
  createEffect(() => {
    if (tab() !== "activity" || feedStarted) return;
    feedStarted = true;
    for (const feed of feeds) void feed.load();
  });

  onCleanup(
    props.tap((event) => {
      if (!ours(event)) return;
      if (feedStarted) feedOf(event).applyEvent(event);
      if (TASK_EVENTS.has(event.kind) && eventItemId(event) !== projectId()) {
        clearTimeout(soon);
        soon = setTimeout(() => void read(), 250);
      }
    }),
  );
  onCleanup(
    props.onReload(() => {
      void read();
      if (feedStarted) for (const feed of feeds) void feed.reload();
    }),
  );

  // ---- Progress and assignees --------------------------------------------
  const statusById = createMemo(() => new Map(p.statuses().map((status) => [status.id, status])));
  const category = (card: ItemCard): StatusCategory | string => statusById().get(card.status_id)?.category ?? card.status_category ?? "unknown";
  const progressTasks = createMemo((): ProgressTask[] => tasks().map((card) => ({ category: category(card), created_at: card.created_at, completed_at: card.completed_at, owner: card.owner })));
  const counts = createMemo(() => progressCounts(progressTasks()));
  const owners = createMemo(() => ownerCounts(progressTasks()));
  const series = createMemo((): DayPoint[] => {
    const project = p.project();
    // To the target date, or to today without one (the wire has no start date: the project's creation is the start).
    const end = (project.due === undefined ? undefined : dateDay(project.due)) ?? minuteNow();
    return daySeries(progressTasks(), project.created_at, end);
  });

  const [owner, setOwner] = createSignal<string | null>(null);
  const showOwner = (id: string | null): void => {
    setOwner(id ?? "none");
    choose("tasks");
  };
  const ownerName = (id: string): string => (id === "none" ? "No owner" : redactText(`@${owners().find((o) => o.id === id)?.name ?? id}`));

  const progress = (
    <section class="item-section project-progress" aria-labelledby="project-progress-head" data-testid="project-progress" data-loaded={loaded() ? "true" : "false"}>
      <div class="section-head">
        <h3 id="project-progress-head">Progress</h3>
      </div>
      <Show when={!failed()} fallback={<LoadError retry={() => void read()} />}>
        <dl class="progress-counts">
          <div>
            <dt class="progress-key" data-series="scope">
              Scope
            </dt>
            <dd data-testid="progress-scope">{loaded() ? counts().scope : "…"}</dd>
          </div>
          <div>
            <dt>Started</dt>
            <dd data-testid="progress-started">{loaded() ? counts().started : "…"}</dd>
          </div>
          <div>
            <dt class="progress-key" data-series="completed">
              Completed
            </dt>
            <dd data-testid="progress-completed">{loaded() ? counts().completed : "…"}</dd>
          </div>
        </dl>
        <Show when={loaded()}>
          <Burndown points={series()} />
        </Show>
        <Show when={capped()}>
          <p class="muted progress-capped" data-testid="progress-capped">
            Progress counts the first {PROGRESS_CAP.toLocaleString()} tasks.
          </p>
        </Show>
      </Show>
    </section>
  );

  const assignees = (
    <section class="item-section project-assignees" aria-labelledby="project-assignees-head" data-testid="project-assignees">
      <div class="section-head">
        <h3 id="project-assignees-head">Assignees</h3>
      </div>
      <Show when={loaded() && !failed()}>
        <Show when={owners().length > 0} fallback={<p class="muted">No tasks yet.</p>}>
          <ul class="assignee-list">
            <For each={owners()}>
              {(row) => (
                <li>
                  <button type="button" class="assignee-row" data-testid="assignee-row" data-agent={row.id ?? "none"} onClick={() => showOwner(row.id)}>
                    <span class="assignee-name">{row.id === null ? "No owner" : redactText(`@${row.name}`)}</span>
                    <span class="assignee-count">{row.count}</span>
                  </button>
                </li>
              )}
            </For>
          </ul>
        </Show>
      </Show>
    </section>
  );

  // ---- The Activity tab ---------------------------------------------------
  const ctx: PartContext = { slug: props.slug, boardId: () => props.boardId, ...(props.boardSlug ? { boardSlug: props.boardSlug } : {}) };
  const describe = (event: EventEnvelope): Described =>
    describeEvent(event, { status: (id) => statusById().get(id) }, "project");
  const merged = createMemo(() => {
    track();
    return mergeFeeds(feeds);
  });
  const feedsLoaded = (): boolean => (track(), feeds.every((feed) => feed.loaded));
  const feedsFailed = (): boolean => (track(), feeds.some((feed) => feed.error !== null));
  const feedsLoading = (): boolean => (track(), feeds.some((feed) => feed.loading));
  /** The events by month, newest first. */
  const months = createMemo(() => {
    const out = new Map<string, EventEnvelope[]>();
    for (const event of withoutSubscriberPairs(merged().items)) {
      const month = new Date(event.at).toLocaleDateString(undefined, { month: "long", year: "numeric" });
      const list = out.get(month);
      if (list === undefined) out.set(month, [event]);
      else list.push(event);
    }
    return out;
  });
  const feedView = (
    <div class="project-feed" data-testid="project-activity" data-loaded={feedsLoaded() ? "true" : "false"}>
      <Show
        when={feedsLoaded() && months().size > 0}
        fallback={
          <Show when={!feedsFailed()}>
            <p class="muted">{feedsLoaded() ? "No activity yet." : "Loading…"}</p>
          </Show>
        }
      >
        {/* Keyed by the month's name, so a new event never rebuilds the months below. */}
        <For each={[...months().keys()]}>
          {(month) => (
            <section class="project-month" aria-label={month} data-testid="project-month">
              <h4 class="project-month-head">{month}</h4>
              <ol class="history activity-list">
                <For each={months().get(month) ?? []}>{(event) => <ActivityEntry event={event} feed={feedOf(event)} track={track} describe={describe} ctx={ctx} boardId={props.boardId} slug={props.slug} now={minuteNow} />}</For>
              </ol>
            </section>
          )}
        </For>
      </Show>
      <Show
        when={feedsFailed()}
        fallback={
          <Show when={feedsLoaded() && merged().next.length > 0}>
            {/* Only the feeds whose rows the list needs next read another page. */}
            <Button variant="secondary" size="sm" class="more" testid="project-activity-more" disabled={feedsLoading()} onClick={() => merged().next.forEach((feed) => void feed.loadMore())}>
              {feedsLoading() ? "Loading…" : "Load more"}
            </Button>
          </Show>
        }
      >
        <LoadError
          retry={() => {
            for (const feed of feeds) if (feed.error !== null) void feed.retry();
          }}
        />
      </Show>
    </div>
  );

  // ---- The Tasks tab --------------------------------------------------------
  const groups = createMemo((): RowGroup[] => {
    const wanted = owner();
    const byStatus = new Map<string, ItemCard[]>();
    for (const card of tasks()) {
      if (wanted !== null && (wanted === "none" ? card.owner !== undefined : card.owner?.id !== wanted)) continue;
      const list = byStatus.get(card.status_id);
      if (list === undefined) byStatus.set(card.status_id, [card]);
      else list.push(card);
    }
    const byRank = (a: ItemCard, b: ItemCard): number => (a.rank < b.rank ? -1 : a.rank > b.rank ? 1 : 0);
    const out: RowGroup[] = [];
    for (const status of p.statuses()) {
      const rows = status.kind === "task" ? byStatus.get(status.id) : undefined;
      if (rows === undefined) continue;
      byStatus.delete(status.id);
      out.push({ id: status.id, name: status.name, category: status.category, color: status.color, rows: rows.sort(byRank) });
    }
    // A status the board's list does not hold yet (still loading, or just added).
    for (const [id, rows] of byStatus) out.push({ id, name: "Other", category: rows[0]?.status_category ?? "unknown", rows: rows.sort(byRank) });
    return out;
  });

  return (
    <div class="project-page" data-testid="project-page" data-tab={tab()}>
      <div class="project-tabs">
        <Tabs id={TABS_ID} tabs={TABS} value={tab()} onChange={choose} label="Project" testid="project-tabs" />
      </div>
      <div role="tabpanel" id={tabIds(TABS_ID, "overview").panel} aria-labelledby={tabIds(TABS_ID, "overview").tab} hidden={tab() !== "overview"} data-testid="project-overview">
        {p.grid(
          <>
            {progress}
            {assignees}
          </>,
        )}
      </div>
      <div role="tabpanel" id={tabIds(TABS_ID, "activity").panel} aria-labelledby={tabIds(TABS_ID, "activity").tab} hidden={tab() !== "activity"} class="project-panel" data-testid="project-activity-tab">
        {feedView}
        {p.activity}
      </div>
      <div role="tabpanel" id={tabIds(TABS_ID, "tasks").panel} aria-labelledby={tabIds(TABS_ID, "tasks").tab} hidden={tab() !== "tasks"} class="project-panel" data-testid="project-tasks">
        <Show when={owner()}>
          {(id) => (
            <p class="project-filter" data-testid="tasks-owner-filter">
              <span>Owner: {ownerName(id())}</span>
              <Button size="sm" testid="tasks-owner-clear" onClick={() => setOwner(null)}>
                Show all
              </Button>
            </p>
          )}
        </Show>
        <Show when={!failed()} fallback={<LoadError retry={() => void read()} />}>
          <Show when={loaded()} fallback={<p class="muted">Loading…</p>}>
            <Show when={groups().length > 0} fallback={<p class="muted">No tasks.</p>}>
              <GroupedRows groups={groups()} slug={props.slug} href={(card) => itemHash(props.slug(), "task", card.number)} label={label} now={minuteNow} testid="project-task-list" />
            </Show>
          </Show>
        </Show>
      </div>
    </div>
  );
}

/** A failed read, with a Retry. */
function LoadError(props: { retry: () => void }): JSX.Element {
  return (
    <p class="notice error page-error" role="alert" data-testid="project-load-error">
      <span>Could not load the project's tasks or activity.</span>
      <Button variant="secondary" size="sm" onClick={() => props.retry()}>
        Retry
      </Button>
    </p>
  );
}

/**
 * The burndown: scope and completed per day, an inline SVG (no chart
 * library). The geometry is the points' attributes; the colors are tokens
 * (project-page.css).
 */
function Burndown(props: { points: readonly DayPoint[] }): JSX.Element {
  const W = 100;
  const H = 40;
  const line = (value: (point: DayPoint) => number): string => {
    const points = props.points;
    const top = Math.max(1, ...points.map((point) => point.scope));
    const last = Math.max(1, points.length - 1);
    return points.map((point, i) => `${((i / last) * W).toFixed(2)},${(H - (value(point) / top) * H).toFixed(2)}`).join(" ");
  };
  const first = (): DayPoint | undefined => props.points[0];
  const end = (): DayPoint | undefined => props.points.at(-1);
  const summary = (): string => {
    const a = first();
    const b = end();
    return a === undefined || b === undefined ? "No progress yet" : `From ${dayText(a.day)} to ${dayText(b.day)}: scope ${a.scope} to ${b.scope} tasks, completed ${a.completed} to ${b.completed}`;
  };
  return (
    <figure class="burndown" data-testid="burndown" data-points={props.points.length}>
      <svg class="burndown-chart" viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none" role="img" aria-label={summary()}>
        <polyline class="burndown-scope" data-testid="burndown-scope" points={line((p) => p.scope)} fill="none" vector-effect="non-scaling-stroke" />
        <polyline class="burndown-completed" data-testid="burndown-completed" points={line((p) => p.completed)} fill="none" vector-effect="non-scaling-stroke" />
      </svg>
      <figcaption class="burndown-axis">
        <span>{first() === undefined ? "" : dayText((first() as DayPoint).day)}</span>
        <span>{end() === undefined ? "" : dayText((end() as DayPoint).day)}</span>
      </figcaption>
    </figure>
  );
}
