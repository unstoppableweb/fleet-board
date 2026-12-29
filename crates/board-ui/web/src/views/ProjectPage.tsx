// A project's page (the item panel's page layout for a project; a lazy
// chunk of its own): the Overview, Activity and Tasks tabs, the tab in the
// address (`…/projects/i/<n>/activity`, `/tasks`). All tabs share the
// Progress (counts and a burndown) and Assignees gutter sections. Overview
// shows the item body; Activity shows the project's item feed and a paged
// list of task activity; Tasks shows the project's tasks by status. The tasks
// are read once (`list_items { project }`, at most `PROGRESS_CAP`) and again
// after a change to one of them, as the Sub-tasks block does.
//
// Everything project-only lives here, so the item panel (a typical task
// open) carries only the loader and its two slots: the page body is built
// by the panel (`grid`, with this chunk's sections at the end of its
// gutter), and the panel's comment section is shown before the activity list.
import { capped } from "./capped";
import { createEffect, createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { PROJECT_MILESTONES_FEATURE, type Agent, type EventEnvelope, type ItemCard, type Label, type Status, type StatusCategory } from "../api/types";
import { replaceAddress, setHash } from "../egress";
import { withoutSubscriberPairs } from "../history";
import { relocate } from "../navGuard";
import { hashQuery, panelItemHash, parseListedRoute, parseRoute, parseUnifiedRoute, withAttachment, withQuery } from "../route";
import { redactText } from "../safeLinks";
import { ActivityFeed, eventItemId, itemLink, PROJECT_ACTIVITY_PAGE } from "../store/activity";
import { ActivityActors } from "../store/activityActors";
import { agentLabel } from "../store/agents";
import { dateDay, daySeries, milestonePercent, ownerCounts, PROGRESS_CAP, progressCounts, type DayPoint, type ProgressTask } from "../store/progress";
import { MilestoneMap } from "../store/milestoneNames";
import { inProjectScope, projectMilestoneEventMatches, ProjectMilestonesController, projectMilestonesDirty, projectTasksDirty } from "../store/projectTasks";
import { ago } from "../time";
import { Button } from "../ui/Button";
import { MilestoneIcon } from "../ui/icons";
import { keepFocusOnChange } from "../ui/layers";
import { Tabs, tabIds, type Tab } from "../ui/Tabs";
import { minuteNow } from "./clock";
import { PresenceDot } from "./Presence";
import { useBoardLabel } from "./Activity";
import { ActivityActor } from "./ActivityActor";
import { GroupedRows, type RowGroup } from "./GroupedRows";
import type { ItemPanelProps } from "./ItemPanel";
import "../styles/project-page.css";

export interface ProjectPageProps {
  /** The item panel's props (the board, the stream, the labels). */
  panel: ItemPanelProps;
  hidden: () => boolean;
  project: () => ItemCard;
  agent: (id: string) => Agent | undefined;
  /** The board's statuses (both kinds, in board order); empty until read. */
  statuses: () => readonly Status[];
  /** Builds the page grid with the shared header, gutter sections and tab panels. */
  grid: (extra: JSX.Element, lane: JSX.Element, pageTop: JSX.Element, overview?: (body: JSX.Element) => JSX.Element) => JSX.Element;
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

const dayText = (at: number): string => new Date(at).toLocaleDateString(undefined, { month: "short", day: "numeric" });

export function ProjectPage(p: ProjectPageProps): JSX.Element {
  const props = p.panel;
  const projectId = (): string => p.project().id;
  const label = (id: string): Label | undefined => {
    props.labelsTick();
    return props.label(id);
  };

  // ---- The tab, local to the waiting pane or in the page address -------
  const inPane = props.layout === "pane";
  const favorite = () => parseUnifiedRoute(location.hash, "favorites/projects")?.item;
  const favoritePath = (slug: string) => `#/favorites/projects/b/${encodeURIComponent(slug)}/i/${props.number}`;
  const route = inPane ? null : parseRoute(location.hash);
  const listed = !inPane && route === null ? parseListedRoute(location.hash) : null;
  const source = listed?.view;
  const unified = listed?.item;
  if (source !== "favorites/projects" && route?.kind !== "project" && (route?.item ?? unified?.number) === props.number && p.project().board_id === props.boardId && p.project().number === props.number) {
    createEffect(() => {
      const path = source === "favorites" && unified
        ? withAttachment(favoritePath(unified.slug), unified.attachment ?? null)
        : panelItemHash(props, "project", props.number, route?.tab, route?.attachment ?? unified?.attachment);
      relocate(withQuery(path, hashQuery(location.hash)));
    });
    return null;
  }
  const tabOf = (): string => parseRoute(location.hash)?.tab ?? favorite()?.tab ?? "overview";
  const [tab, setTab] = createSignal(inPane ? "overview" : tabOf());
  const onHash = (): void => void setTab(tabOf());
  if (!inPane) {
    window.addEventListener("hashchange", onHash);
    onCleanup(() => window.removeEventListener("hashchange", onHash));
  }
  const choose = (id: string, replace = false): void => {
    const next = id === "activity" || id === "tasks" ? id : undefined;
    if (inPane) {
      setTab(next ?? "overview");
      return;
    }
    const source = favorite();
    const path = source
      ? withAttachment(favoritePath(source.slug) + (next ? `/${next}` : ""), source.attachment ?? null)
      : panelItemHash(props, "project", props.number, next, parseRoute(location.hash)?.attachment);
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
  const [progressCapped, setCapped] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  const abort = new AbortController();
  let reading = false;
  let dirty = false;
  let soon: ReturnType<typeof setTimeout> | undefined;
  onCleanup(() => {
    abort.abort();
    clearTimeout(soon);
  });
  const read = async (): Promise<void> => {
    clearTimeout(soon);
    soon = undefined;
    if (reading) {
      dirty = true;
      return;
    }
    dirty = false;
    reading = true;
    try {
      const found = new Map<string, ItemCard>();
      let after: string | undefined;
      for (let remaining = PROGRESS_CAP; remaining > 0; remaining -= PAGE) {
        const page = await props.rpc("list_items", { board: props.boardId, kind: "task", project: projectId(), limit: Math.min(PAGE, remaining), ...(after === undefined ? {} : { after }) }, abort.signal);
        if (abort.signal.aborted) return;
        for (const card of page.items) found.set(card.id, card);
        after = page.next;
        if (after === undefined) break;
      }
      setTasks([...found.values()]);
      setCapped(after !== undefined);
      setFailed(false);
      setLoaded(true);
    } catch {
      if (abort.signal.aborted) return;
      setFailed(true);
      setLoaded(true);
    } finally {
      reading = false;
      if (dirty && soon === undefined && !abort.signal.aborted) void read();
    }
  };
  void read();
  const taskIds = createMemo(() => new Set(tasks().map((task) => task.id)));

  const milestoneNames = new MilestoneMap();
  const milestonesEnabled = props.features?.includes(PROJECT_MILESTONES_FEATURE) ?? false;
  const milestones = milestonesEnabled ? new ProjectMilestonesController(props.rpc, projectId, props.onUnauthorized, 250, milestoneNames) : null;
  const [msTick, setMsTick] = createSignal(0, { equals: false });
  const [showMsLoading, setShowMsLoading] = createSignal(false);
  if (milestones !== null) {
    onCleanup(milestones.subscribe(() => setMsTick(0)));
    onCleanup(() => milestones.dispose());
    const msTimer = setTimeout(() => setShowMsLoading(true), 200);
    onCleanup(() => clearTimeout(msTimer));
    void milestones.load();
  }

  const tasksFeed = new ActivityFeed(props.rpc, props.boardId, { project: projectId() }, PROJECT_ACTIVITY_PAGE);
  const actors = new ActivityActors(props.rpc, p.agent);
  createEffect(() => actors.setActive(tab() === "activity" && !p.hidden()));
  onCleanup(() => actors.dispose());
  const [tick, setTick] = createSignal(0, { equals: false });
  const track = (): void => void tick();
  onCleanup(tasksFeed.subscribe(() => setTick(0)));
  onCleanup(() => tasksFeed.dispose());
  let actSection: HTMLElement | undefined;
  let actHead: HTMLHeadingElement | undefined;
  let actRefresh: HTMLButtonElement | undefined;
  // Move focus off ephemeral rows or controls before a reload removes them.
  const keepFocusInActivity = (): void => {
    if (tab() !== "activity" || !actSection?.isConnected) return;
    const active = document.activeElement;
    if (active === null || !actSection.contains(active) || active === actHead || active === actRefresh) return;
    actHead?.focus({ preventScroll: true });
  };
  const reloadActivity = (): void => {
    keepFocusInActivity();
    void tasksFeed.reload();
  };
  let activityOpened = false;
  let refreshOnLive = false;
  const refreshActivity = (): void => {
    if (activityOpened) reloadActivity();
  };
  createEffect(() => {
    if (tab() !== "activity" || activityOpened) return;
    activityOpened = true;
    refreshActivity();
  });
  createEffect(() => {
    const state = props.streamState?.();
    if (state === "reconnecting" || state === "offline") refreshOnLive = true;
    else if (state === "live" && refreshOnLive) {
      refreshOnLive = false;
      refreshActivity();
    }
  });

  onCleanup(
    props.tap((event) => {
      if (milestones !== null && projectMilestonesDirty(event, props.boardId, projectId(), taskIds())) {
        milestones.schedule();
      }
      if (milestones !== null && projectMilestoneEventMatches(event, projectId())) {
        if (milestoneNames.applyEvent(event) !== undefined) setMsTick(0);
        return;
      }
      if (event.item === projectId()) {
        if (event.kind === "comment_deleted" || event.kind === "comment_revisions_purged") p.refreshComments();
        return;
      }
      // Task Activity grows live: only this project's tasks (the feed itself ignores older seqs).
      // By the event's own project scope too (the daemon's rule), not only the loaded list: a task
      // added or moved in after the list was read, or past its cap, still shows.
      const itemId = eventItemId(event);
      if (activityOpened && itemId !== undefined && (taskIds().has(itemId) || inProjectScope(event, projectId()))) tasksFeed.applyEvent(event);
      if (!projectTasksDirty(event, props.boardId, projectId(), taskIds())) return;
      if (!dirty) soon = setTimeout(() => void read(), 250);
      dirty = true;
    }),
  );
  onCleanup(props.onReload(() => {
    refreshOnLive = false;
    milestoneNames.clear();
    refreshActivity();
    void read();
    void milestones?.load(true);
  }));

  // ---- Progress and assignees --------------------------------------------
  const statusById = createMemo(() => new Map(p.statuses().map((status) => [status.id, status])));
  const category = (card: ItemCard): StatusCategory | string => statusById().get(card.status_id)?.category ?? card.status_category ?? "unknown";
  const progressTasks = createMemo((): ProgressTask[] => tasks().map((card) => ({ category: category(card), created_at: card.created_at, completed_at: card.completed_at, owner: card.owner })));
  const counts = createMemo(() => progressCounts(progressTasks()));
  const owners = createMemo(() => ownerCounts(progressTasks()));
  const assigneeRows = capped(owners);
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
    <section class="item-section project-summary" aria-labelledby="project-progress-head" data-testid="project-progress" data-loaded={loaded() ? "true" : "false"}>
      <h3 id="project-progress-head">Progress</h3>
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
              <dt class="progress-key" data-series="started">Started</dt>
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
        <Show when={progressCapped()}>
          <p class="muted progress-capped" data-testid="progress-capped">
            Progress counts the first {PROGRESS_CAP.toLocaleString()} tasks.
          </p>
        </Show>
      </Show>
    </section>
  );

  let msSection: HTMLElement | undefined;
  const msRows = () => (msTick(), milestones?.rows ?? []);
  const milestoneRows = capped(msRows, undefined, (row) => row.milestone.id);
  const msUnassigned = () => (msTick(), milestones?.unassigned ?? { scope: 0, started: 0, completed: 0 });
  const msLoaded = () => (msTick(), milestones?.loaded ?? false);
  const msFailed = () => (msTick(), milestones?.failed ?? false);
  const msHidden = () => (msTick(), milestones?.hidden ?? false);
  const msBusy = () => (msTick(), milestones?.busy ?? false);
  const msHasRows = () => msRows().length > 0;
  const showMilestonesSection = () =>
    milestones !== null &&
    !msHidden() &&
    (msFailed() || (!msLoaded() && showMsLoading()) || (msLoaded() && msHasRows()));
  keepFocusOnChange(
    () => `${showMilestonesSection()}:${msFailed()}`,
    (el) => msSection?.contains(el) === true,
    () => msSection?.closest<HTMLElement>(".item-panel") ?? undefined,
  );
  const milestoneSummary = (counts: { scope: number; completed: number }): string =>
    `${counts.completed} of ${counts.scope} ${counts.scope === 1 ? "task" : "tasks"} done, ${milestonePercent(counts)}%`;
  const msError = (refresh: boolean): JSX.Element => (
    <p class="notice error page-error" role={refresh ? undefined : "alert"} data-testid="milestones-error">
      <span>{refresh ? "Could not refresh milestones." : "Could not load milestones."}</span>
      <Button variant="secondary" size="sm" testid="milestones-retry" busy={msBusy()} onClick={() => void milestones?.load()}>
        {msBusy() ? "Loading…" : "Retry"}
      </Button>
    </p>
  );

  const milestonesSection = (
    <Show when={showMilestonesSection()}>
      <section ref={msSection} class="item-section project-summary" aria-labelledby="project-milestones-head" data-testid="project-milestones" data-loaded={msLoaded() ? "true" : "false"}>
        <h3 id="project-milestones-head">Milestones</h3>
        <Show
          when={msHasRows()}
          fallback={
            <Show when={!msFailed()} fallback={msError(false)}>
              <p class="muted" role="status" data-testid="milestones-loading">Loading…</p>
            </Show>
          }
        >
          <Show when={msFailed()}>{msError(true)}</Show>
          <ul class="column-list project-milestones-list">
            <For each={milestoneRows.shown()}>
              {(row) => {
                const name = () => (msTick(), redactText(milestoneNames.nameOf(row.milestone.id, row.milestone.name)));
                const done = () => row.counts.scope > 0 && row.counts.completed === row.counts.scope;
                const summary = () => milestoneSummary(row.counts);
                return (
                  <li class="milestone-row" data-testid="project-milestone-row" data-milestone={row.milestone.id} data-done={done() ? "true" : undefined}>
                    {MilestoneIcon(done())}
                    <span class="milestone-name" title={name()}>{name()}</span>
                    <span class="milestone-stats" title={summary()}>
                      <span class="sr-only">{summary()}</span>
                      <span class="milestone-count" data-testid="project-milestone-count" aria-hidden="true">{row.counts.completed}/{row.counts.scope}</span>
                      <span class="milestone-percent" data-testid="project-milestone-percent" aria-hidden="true">{milestonePercent(row.counts)}%</span>
                    </span>
                  </li>
                );
              }}
            </For>
          </ul>
          {milestoneRows.more()}
          <div class="milestone-row" data-testid="project-milestone-unassigned" data-unassigned="true">
            {MilestoneIcon(false)}
            <span class="milestone-name">No milestone</span>
            <span class="milestone-stats" title={milestoneSummary(msUnassigned())}>
              <span class="sr-only">{milestoneSummary(msUnassigned())}</span>
              <span class="milestone-count" data-testid="project-milestone-count" aria-hidden="true">{msUnassigned().completed}/{msUnassigned().scope}</span>
              <span class="milestone-percent" data-testid="project-milestone-percent" aria-hidden="true">{milestonePercent(msUnassigned())}%</span>
            </span>
          </div>
        </Show>
      </section>
    </Show>
  );

  const assignees = (
    <section class="item-section project-summary" aria-labelledby="project-assignees-head" data-testid="project-assignees">
      <h3 id="project-assignees-head">Assignees</h3>
      <Show when={!failed()} fallback={<LoadError retry={() => void read()} />}>
        <Show when={loaded()} fallback={<p class="muted">Loading…</p>}>
          <Show when={owners().length > 0} fallback={<p class="muted">No tasks yet.</p>}>
            <ul class="column-list">
              <For each={assigneeRows.shown()}>
                {(row) => {
                  const agent = () => row.id === null ? undefined : p.agent(row.id);
                  return (
                    <li>
                      <button type="button" class="prop-row prop-btn assignee-row" data-testid="assignee-row" data-agent={row.id ?? "none"} onClick={() => showOwner(row.id)}>
                        <Show when={agent()}>{(known) => <PresenceDot ui={props.presence ?? null} agent={known()} />}</Show>
                        <span class="assignee-name">{row.id === null ? row.name : agentLabel(agent() ?? row)}</span>
                        <span class="assignee-count">{row.count}</span>
                      </button>
                    </li>
                  );
                }}
              </For>
            </ul>
            {assigneeRows.more()}
          </Show>
        </Show>
      </Show>
    </section>
  );

  // ---- The Activity tab ---------------------------------------------------
  const activityItems = createMemo(() => {
    track();
    return withoutSubscriberPairs(tasksFeed.items, true);
  });
  const loadingActivity = (): boolean => (track(), tasksFeed.loading);
  let actList: HTMLOListElement | undefined;
  let actMore: HTMLButtonElement | undefined;
  const [actListEl, setActListEl] = createSignal<HTMLOListElement>();
  const [listOverflows, setListOverflows] = createSignal(false);
  const [newestInView, setNewestInView] = createSignal(true);
  const [jumpBtn, setJumpBtn] = createSignal<HTMLButtonElement>();
  const [jumpFocused, setJumpFocused] = createSignal(false);
  const hasActivityRows = createMemo(() => tab() === "activity" && activityItems().length > 0);
  const showJumpNewest = createMemo(() => hasActivityRows() && listOverflows() && (!newestInView() || jumpFocused()));
  // Move focus to the section heading before hiding a focused Jump to newest button.
  const setJumpState = (overflows: boolean, inView: boolean): void => {
    if (!overflows) {
      const btn = jumpBtn();
      if (btn !== undefined && document.activeElement === btn && tab() === "activity" && actSection?.isConnected) actHead?.focus({ preventScroll: true });
    }
    setNewestInView(inView);
    setListOverflows(overflows);
  };
  // Set while a Load older request runs: measures the saved reading position again, so a jump that moves the
  // panel before the page arrives keeps the reader where the jump put them.
  let rebaseReading: (() => void) | undefined;
  const jumpToNewest = (): void => {
    const row = actList?.lastElementChild;
    if (!(row instanceof HTMLElement) || !row.isConnected) return;
    if (!row.hasAttribute("tabindex")) {
      row.tabIndex = -1;
      // The attribute is only for the jump: a later click on the row must not focus it.
      row.addEventListener("blur", () => row.removeAttribute("tabindex"), { once: true });
    }
    row.scrollIntoView({ block: "nearest" });
    rebaseReading?.();
    row.focus({ preventScroll: true });
    setJumpFocused(false);
    setNewestInView(isEntryInView(row, actList?.closest<HTMLElement>(".panel-body") ?? null));
  };
  createEffect(() => {
    if (!showJumpNewest()) {
      setJumpFocused(false);
      return;
    }
    const btn = jumpBtn();
    if (btn === undefined || !btn.isConnected) return;
    const onFocus = (): void => void setJumpFocused(true);
    const onBlur = (): void => void setJumpFocused(false);
    btn.addEventListener("focus", onFocus);
    btn.addEventListener("blur", onBlur);
    setJumpFocused(document.activeElement === btn);
    onCleanup(() => {
      btn.removeEventListener("focus", onFocus);
      btn.removeEventListener("blur", onBlur);
    });
  });
  // Measures the newest row against the scroll container; the effect below sets it and the rows effect calls it.
  let refreshNewest: (() => void) | undefined;
  createEffect(() => {
    const list = actListEl();
    if (!hasActivityRows() || list === undefined || !list.isConnected) return setJumpState(false, true);
    const scroller = list.closest<HTMLElement>(".panel-body");
    let frame = 0;
    let watched: Element | null = null;
    const measure = (): void => {
      frame = 0;
      const last = list.lastElementChild;
      if (last === null || !last.isConnected) return setJumpState(false, true);
      // A list that fits the panel is short: it never needs the control, wherever it sits in the panel.
      const room = scroller ? scroller.clientHeight : window.innerHeight;
      const overflows = list.getBoundingClientRect().height > room;
      setJumpState(overflows, !overflows || isEntryInView(last, scroller));
    };
    const schedule = (): void => {
      if (frame === 0) frame = requestAnimationFrame(measure);
    };
    const observer =
      typeof IntersectionObserver === "undefined"
        ? undefined
        : new IntersectionObserver(schedule, { root: scroller, threshold: [0, 0.95, 1] });
    // The panel can change size without a window resize (a header that wraps), and the list can change height.
    const resizer = typeof ResizeObserver === "undefined" ? undefined : new ResizeObserver(schedule);
    resizer?.observe(list);
    if (scroller) resizer?.observe(scroller);
    const watch = (): void => {
      const last = list.lastElementChild;
      if (last === watched) return;
      if (watched !== null) observer?.unobserve(watched);
      watched = last;
      if (last !== null) observer?.observe(last);
    };
    refreshNewest = () => {
      watch();
      schedule();
    };
    watch();
    measure();
    const target: EventTarget = scroller ?? window;
    target.addEventListener("scroll", schedule, { passive: true });
    window.addEventListener("resize", schedule, { passive: true });
    onCleanup(() => {
      refreshNewest = undefined;
      if (frame !== 0) cancelAnimationFrame(frame);
      target.removeEventListener("scroll", schedule);
      window.removeEventListener("resize", schedule);
      observer?.disconnect();
      resizer?.disconnect();
    });
  });
  // The rows changed (a live event, a page, a reload): watch the new newest row and measure once per frame.
  createEffect(() => {
    activityItems();
    refreshNewest?.();
  });
  const loadOlderActivity = async (from?: HTMLButtonElement): Promise<void> => {
    const beforeFirst = activityItems()[0]?.seq;
    const anchor = actList?.firstElementChild ?? null;
    let anchorTop = anchor?.getBoundingClientRect().top;
    const scroller = actList?.closest<HTMLElement>(".panel-body") ?? document.scrollingElement;
    // The viewer may scroll while the request runs: measure again, so that scroll is kept.
    const scrollTarget: EventTarget | null = scroller === document.scrollingElement ? document : scroller;
    const onScroll = (): void => {
      anchorTop = anchor?.getBoundingClientRect().top;
    };
    rebaseReading = onScroll;
    scrollTarget?.addEventListener("scroll", onScroll, { passive: true });
    const trigger = from ?? actMore;
    let keepFocus = trigger !== undefined && document.activeElement === trigger;
    const onFocusIn = (e: FocusEvent): void => {
      if (e.target !== trigger) keepFocus = false;
    };
    if (tasksFeed.error !== null) keepFocusInActivity();
    if (keepFocus) document.addEventListener("focusin", onFocusIn, true);
    try {
      await (tasksFeed.error !== null ? tasksFeed.retry() : tasksFeed.loadMore());
    } finally {
      if (rebaseReading === onScroll) rebaseReading = undefined;
      scrollTarget?.removeEventListener("scroll", onScroll);
      document.removeEventListener("focusin", onFocusIn, true);
    }
    if (abort.signal.aborted || tab() !== "activity" || !actSection?.isConnected) return;
    if (scroller && anchor?.isConnected && anchorTop !== undefined) {
      const delta = anchor.getBoundingClientRect().top - anchorTop;
      if (delta !== 0) scroller.scrollTop += delta;
    }
    if (!keepFocus) return;
    if (tasksFeed.error !== null) actSection.querySelector<HTMLElement>('[data-testid="project-activity-error"] button')?.focus({ preventScroll: true });
    else if (tasksFeed.more) actMore?.focus({ preventScroll: true });
    else if (activityItems()[0]?.seq !== beforeFirst && actList?.isConnected && actList.firstElementChild instanceof HTMLElement) {
      const row = actList.firstElementChild;
      if (!row.hasAttribute("tabindex")) row.tabIndex = -1;
      row.focus({ preventScroll: true });
    } else actHead?.focus({ preventScroll: true });
  };
  const feedView = (
    <section class="item-section" aria-labelledby="project-task-activity-head" aria-busy={loadingActivity()} data-testid="project-activity" data-loaded={(track(), tasksFeed.loaded) ? "true" : "false"} ref={actSection}>
      <div class="section-head">
        <h3 id="project-task-activity-head" tabindex="-1" ref={actHead}>
          Task Activity
        </h3>
        <Button size="sm" busy={loadingActivity()} ref={(el) => (actRefresh = el)} onClick={reloadActivity}>
          Refresh
        </Button>
        <Show when={hasActivityRows() && listOverflows()}>
          <span class="activity-jump-slot" inert={!showJumpNewest()}>
            <Button size="sm" testid="project-activity-jump-newest" ref={setJumpBtn} onClick={jumpToNewest}>
              Jump to newest
            </Button>
          </span>
        </Show>
      </div>
      <Show
        when={(track(), tasksFeed.error !== null)}
        fallback={
          <Show when={(track(), tasksFeed.more)}>
            <Button variant="secondary" size="sm" class="more" testid="project-activity-more" busy={loadingActivity()} ref={(el) => (actMore = el)} onClick={() => void loadOlderActivity()}>
              {loadingActivity() ? "Loading…" : "Load older"}
            </Button>
          </Show>
        }
      >
        <LoadError activity busy={loadingActivity()} retry={(el) => void loadOlderActivity(el)} />
      </Show>
      <Show
        when={activityItems().length > 0}
        fallback={
          <Show when={(track(), tasksFeed.error === null && !tasksFeed.more)}>
            <p class="muted">{(track(), tasksFeed.loaded) ? "No activity yet." : "Loading…"}</p>
          </Show>
        }
      >
        <ol
          class="history activity-list"
          ref={(el) => {
            actList = el;
            setActListEl(el);
          }}
        >
          <For each={activityItems()}>{(event) => <TaskActivityRow event={event} feed={tasksFeed} actors={actors} track={track} boardId={props.boardId} slug={props.slug} addressBoard={props.addressBoard} />}</For>
        </ol>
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

  const lane = (
    <>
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
                <GroupedRows groups={groups()} card={(card) => card} href={(card) => panelItemHash(props, "task", card.number)} label={label} now={minuteNow} testid="project-task-list" />
              </Show>
            </Show>
          </Show>
        </Show>
      </div>
    </>
  );
  const pageTop = (
    <div class="page-top">
      {p.top}
      <div>
        <Tabs id={TABS_ID} tabs={TABS} value={tab()} onChange={choose} label="Project" testid="project-tabs" />
      </div>
    </div>
  );
  return (
    <div class="project-page" data-testid="project-page" data-tab={tab()}>
      {p.grid(
        <>
          {progress}
          {milestonesSection}
          {assignees}
        </>,
        lane,
        pageTop,
        (body) => (
          <div role="tabpanel" id={tabIds(TABS_ID, "overview").panel} aria-labelledby={tabIds(TABS_ID, "overview").tab} hidden={tab() !== "overview"} class="project-panel" data-testid="project-overview">
            {body}
          </div>
        ),
      )}
    </div>
  );
}

function isEntryInView(entry: Element, scroller: HTMLElement | null): boolean {
  const er = entry.getBoundingClientRect();
  if (er.height === 0 && er.width === 0) return true;
  const top = scroller ? scroller.getBoundingClientRect().top : 0;
  const bottom = scroller ? scroller.getBoundingClientRect().bottom : window.innerHeight;
  if (er.height > bottom - top) return er.top <= top + 1 && er.bottom >= bottom - 1;
  return er.top >= top - 1 && er.bottom <= bottom + 1;
}

function activityVerb(kind: string): string {
  switch (kind) {
    case "item_created": return "created";
    case "item_deleted": return "deleted";
    case "comment_added": return "commented";
    case "item_moved":
    case "item_board_changed": return "moved";
    case "attachment_added": return "attached a file";
    case "item_updated":
    case "comment_edited": return "edited";
    default: return "updated";
  }
}

function TaskActivityRow(p: { event: EventEnvelope; feed: ActivityFeed; actors: ActivityActors; track: () => void; boardId: string; slug: () => string; addressBoard?: string }): JSX.Element {
  const boardLabel = useBoardLabel();
  const id = eventItemId(p.event);
  const item = createMemo(() => {
    p.track();
    return id === undefined ? undefined : p.feed.item(id);
  });
  createEffect(() => {
    if (id !== undefined && item() === undefined) p.feed.resolve(id);
  });
  const at = p.event.at;
  return (
    <li class="history-entry activity-entry activity-item" data-testid="activity-entry" data-kind={p.event.kind}>
      <ActivityActor event={p.event} actors={p.actors} />
      <span>{activityVerb(p.event.kind)}</span>
      <Show when={item()?.gone ? undefined : item()} fallback={<span class="muted">{item()?.gone ? "a deleted task" : "a task"}</span>}>
        {(task) => {
          const link = createMemo(() => itemLink(task(), p.boardId, p.slug(), boardLabel, p.addressBoard));
          const name = createMemo(() => redactText(link().label));
          return <a href={link().href} aria-label={name()} title={name()}>#{task().number}</a>;
        }}
      </Show>
      <Show when={item() === undefined && id !== undefined && (p.track(), p.feed.lookupFailed(id))}>
        <Button variant="secondary" size="sm" onClick={() => id !== undefined && p.feed.resolve(id, true)}>Retry</Button>
      </Show>
      <span class="spacer" />
      <time dateTime={new Date(at).toISOString()}>{ago(at, minuteNow())}</time>
    </li>
  );
}

/** A failed read, with a Retry. */
function LoadError(props: { retry: (button?: HTMLButtonElement) => void; activity?: boolean; busy?: boolean }): JSX.Element {
  let button: HTMLButtonElement | undefined;
  return (
    <p class="notice error page-error" role="alert" data-testid={props.activity ? "project-activity-error" : "project-load-error"}>
      <span>{props.activity ? "Could not load the task activity." : "Could not load the project's tasks."}</span>
      <Button variant="secondary" size="sm" ref={(el) => (button = el)} busy={props.busy} onClick={() => props.retry(button)}>
        {props.busy ? "Loading…" : "Retry"}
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
