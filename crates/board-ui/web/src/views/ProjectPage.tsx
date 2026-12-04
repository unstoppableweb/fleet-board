// A project's page (the item panel's page layout for a project; a lazy
// chunk of its own): the Overview, Activity and Tasks tabs, the tab in the
// address (`…/projects/i/<n>/activity`, `/tasks`). Overview is the item's
// page body with two gutter sections, Progress (counts and a burndown) and
// Assignees; Activity shows the project's item feed and a paged list of
// task activity; Tasks is the project's tasks by status. The
// tasks are read once (`list_items { project }`, at most `PROGRESS_CAP`) and
// again after a change to one of them, as the Sub-tasks block does.
//
// Everything project-only lives here, so the item panel (a typical task
// open) carries only the loader and its two slots: the page body is built
// by the panel (`grid`, with this chunk's sections at the end of its
// gutter), and the panel's comment section is shown before the activity list.
import { createEffect, createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import type { EventEnvelope, ItemCard, Label, Status, StatusCategory } from "../api/types";
import { replaceAddress, setHash } from "../egress";
import { describeEvent, readChanges, withoutSubscriberPairs, type Described } from "../history";
import { hashQuery, itemHash, parseRoute, withQuery } from "../route";
import { redactText } from "../safeLinks";
import { ActivityFeed, eventItemId } from "../store/activity";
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
  /** Builds the Overview body, with `extra` at the end of its gutter. */
  grid: (extra: JSX.Element) => JSX.Element;
  /** The title and waiting controls, shared across tabs. */
  top: JSX.Element;
  /** The item panel's activity section, shown in the Activity tab. */
  activity: JSX.Element;
  refreshComments: () => void;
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
const ACTIVITY_RELOAD_EVENTS = new Set(["item_deleted", "comment_deleted", "comment_revisions_purged", "attachment_removed"]);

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
  const choose = (id: string, replace = false): void => {
    const next = id === "activity" || id === "tasks" ? id : undefined;
    const path = itemHash(props.slug(), "project", props.number, next, parseRoute(location.hash)?.attachment);
    const hash = withQuery(path, hashQuery(location.hash));
    if (!replace) setHash(hash);
    else {
      replaceAddress(history.state, location.search + hash);
      onHash();
    }
  };

  // ---- The project's tasks ---------------------------------------------
  const [tasks, setTasks] = createSignal<ItemCard[]>([]);
  const [loaded, setLoaded] = createSignal(false);
  const [capped, setCapped] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let alive = true;
  onCleanup(() => (alive = false));
  let reading = false;
  let refresh = false;
  let soon: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => clearTimeout(soon));
  const read = async (): Promise<void> => {
    clearTimeout(soon);
    soon = undefined;
    if (reading) {
      refresh = true;
      return;
    }
    reading = true;
    try {
      const found = new Map<string, ItemCard>();
      let after: string | undefined;
      for (let remaining = PROGRESS_CAP; remaining > 0; remaining -= PAGE) {
        const page = await props.rpc("list_items", { board: props.boardId, kind: "task", project: projectId(), limit: Math.min(PAGE, remaining), ...(after === undefined ? {} : { after }) });
        if (!alive || refresh) return;
        for (const card of page.items) found.set(card.id, card);
        after = page.next;
        if (after === undefined) break;
      }
      setTasks([...found.values()]);
      setCapped(after !== undefined);
      setFailed(false);
      setLoaded(true);
    } catch {
      if (!alive || refresh) return;
      setFailed(true);
      setLoaded(true);
    } finally {
      reading = false;
      if (refresh && alive) {
        refresh = false;
        void read();
      }
    }
  };
  void read();
  const taskIds = createMemo(() => new Set(tasks().map((task) => task.id)));

  const tasksFeed = new ActivityFeed(props.rpc, props.boardId, { project: projectId() });
  const [tick, setTick] = createSignal(0, { equals: false });
  const track = (): void => void tick();
  onCleanup(tasksFeed.subscribe(() => setTick(0)));
  onCleanup(() => tasksFeed.dispose());
  let activityOpened = false;
  createEffect(() => {
    if (tab() !== "activity" || activityOpened) return;
    activityOpened = true;
    void tasksFeed.reload();
  });

  onCleanup(
    props.tap((event) => {
      if (event.kind === "statuses_reordered") {
        if (reading && event.board === props.boardId) refresh = true;
        return;
      }
      const id = eventItemId(event);
      if (id === undefined) return;
      if (id === projectId()) {
        if (event.kind === "comment_deleted" || event.kind === "comment_revisions_purged") p.refreshComments();
        return;
      }
      const taskChanged = TASK_EVENTS.has(event.kind);
      const activityChanged = activityOpened && ACTIVITY_RELOAD_EVENTS.has(event.kind);
      if (!taskChanged && !activityChanged) return;
      const data = isRecord(event.data) ? event.data : {};
      const card = isRecord(data.item) ? data.item : undefined;
      const change = readChanges(data)?.find((field) => field.field === "project_id");
      const left = change?.field === "project_id" && change.from?.id === projectId();
      const inProject = left || (data.departure !== true && card?.project_id === projectId()) || (event.kind === "item_deleted" && data.project_id === projectId()) || taskIds().has(id);
      if (taskChanged && inProject) soon ??= setTimeout(() => void read(), 250);
      if (!activityChanged) return;
      if (inProject || tasksFeed.items.some((row) => eventItemId(row) === id)) void tasksFeed.reload();
      else if (event.kind === "comment_deleted" || event.kind === "comment_revisions_purged") {
        void props.rpc("get_item", { item: id }).then(({ item }) => {
          if (alive && item.project_id === projectId()) void tasksFeed.reload();
        }, () => undefined);
      }
    }),
  );
  onCleanup(props.onReload(() => void read()));

  // ---- Progress and assignees --------------------------------------------
  const statusById = createMemo(() => new Map(p.statuses().map((status) => [status.id, status])));
  const category = (card: ItemCard): StatusCategory | string => statusById().get(card.status_id)?.category ?? card.status_category ?? "unknown";
  const progressTasks = createMemo((): ProgressTask[] => tasks().map((card) => ({ category: category(card), created_at: card.created_at, completed_at: card.completed_at, owner: card.owner })));
  const counts = createMemo(() => progressCounts(progressTasks()));
  const owners = createMemo(() => ownerCounts(progressTasks()));
  const series = createMemo((): DayPoint[] => {
    const project = p.project();
    const end = Math.max(minuteNow(), dateDay(project.due ?? "") ?? 0);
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
        <Show when={loaded()} fallback={<p class="muted">Loading…</p>}>
          <dl class="progress-counts">
            <div>
              <dt class="progress-key" data-series="scope">
                Scope
              </dt>
              <dd data-testid="progress-scope">{counts().scope}</dd>
            </div>
            <div>
              <dt>Started</dt>
              <dd data-testid="progress-started">{counts().started}</dd>
            </div>
            <div>
              <dt class="progress-key" data-series="completed">
                Completed
              </dt>
              <dd data-testid="progress-completed">{counts().completed}</dd>
            </div>
          </dl>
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
      <Show when={!failed()} fallback={<LoadError retry={() => void read()} />}>
        <Show when={loaded()} fallback={<p class="muted">Loading…</p>}>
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
      </Show>
    </section>
  );

  // ---- The Activity tab ---------------------------------------------------
  const ctx: PartContext = { slug: props.slug, boardId: () => props.boardId, ...(props.boardSlug ? { boardSlug: props.boardSlug } : {}) };
  const describe = (event: EventEnvelope): Described =>
    describeEvent(event, { status: (id) => statusById().get(id) }, "project");
  const activityItems = createMemo(() => {
    track();
    return withoutSubscriberPairs(tasksFeed.items);
  });
  const loadingActivity = (): boolean => (track(), tasksFeed.loading);
  const feedView = (
    <section class="item-section" aria-labelledby="project-task-activity-head" aria-busy={loadingActivity()} data-testid="project-activity" data-loaded={(track(), tasksFeed.loaded) ? "true" : "false"}>
      <div class="section-head">
        <h3 id="project-task-activity-head">Tasks' activity</h3>
        <Button size="sm" disabled={loadingActivity()} onClick={() => void tasksFeed.reload()}>
          Refresh
        </Button>
      </div>
      <Show
        when={activityItems().length > 0}
        fallback={
          <Show when={(track(), tasksFeed.error === null && !tasksFeed.more)}>
            <p class="muted">{(track(), tasksFeed.loaded) ? "No activity yet." : "Loading…"}</p>
          </Show>
        }
      >
        <ol class="history activity-list">
          <For each={activityItems()}>{(event) => <ActivityEntry event={event} feed={tasksFeed} track={track} describe={describe} ctx={ctx} boardId={props.boardId} slug={props.slug} now={minuteNow} />}</For>
        </ol>
      </Show>
      <Show
        when={(track(), tasksFeed.error !== null)}
        fallback={
          <Show when={(track(), tasksFeed.more)}>
            <Button variant="secondary" size="sm" class="more" testid="project-activity-more" disabled={loadingActivity()} onClick={() => void tasksFeed.loadMore()}>
              {loadingActivity() ? "Loading…" : "Older"}
            </Button>
          </Show>
        }
      >
        <LoadError activity retry={() => void tasksFeed.retry()} />
      </Show>
    </section>
  );

  // ---- The Tasks tab --------------------------------------------------------
  const groups = createMemo((): RowGroup[] => {
    if (tab() !== "tasks") return [];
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
      <div class="project-top">{p.top}</div>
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
        {p.activity}
        {feedView}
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
        <Show when={tab() === "tasks"}>
          <Show when={!failed()} fallback={<LoadError retry={() => void read()} />}>
            <Show when={loaded()} fallback={<p class="muted">Loading…</p>}>
              <Show when={groups().length > 0} fallback={<p class="muted">No tasks.</p>}>
                <GroupedRows groups={groups()} href={(card) => itemHash(props.slug(), "task", card.number)} label={label} now={minuteNow} testid="project-task-list" />
              </Show>
            </Show>
          </Show>
        </Show>
      </div>
    </div>
  );
}

/** A failed read, with a Retry. */
function LoadError(props: { retry: () => void; activity?: boolean }): JSX.Element {
  return (
    <p class="notice error page-error" role="alert" data-testid={props.activity ? "project-activity-error" : "project-load-error"}>
      <span>{props.activity ? "Could not load the tasks' activity." : "Could not load the project's tasks."}</span>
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
    if (a === undefined || b === undefined) return "No progress yet";
    if (a === b) return `${dayText(a.day)}: scope ${a.scope} tasks, completed ${a.completed}`;
    return `From ${dayText(a.day)} to ${dayText(b.day)}: scope ${a.scope} to ${b.scope} tasks, completed ${a.completed} to ${b.completed}`;
  };
  return (
    <Show when={props.points.length > 1} fallback={<p class="muted">{summary()}</p>}>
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
    </Show>
  );
}
