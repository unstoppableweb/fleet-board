// The item detail panel (`#/b/<slug>[/projects]/i/<n>`): one item's fields,
// markdown description (inline edit), links, free-form fields, a task's dependencies, an activity feed (history with
// values and status messages, and comments interleaved by time; an older
// client's progress note reads as a comment), owner and subscriber pickers,
// Subscribe/Unsubscribe, an inline title editor, and the `@` autocomplete in the title, description and
// comment editors; mentions render with the agent's current name.
// Live from the board view's stream. Every agent-written string is text or
// markdown built as DOM (`Markdown`), never HTML.
import { createEffect, createMemo, createSignal, For, Match, on, onCleanup, onMount, Show, Switch, useContext, type Accessor, type JSX } from "solid-js";
import { Button, IconButton } from "../ui/Button";
import { Notice } from "../ui/Notice";
import type { BoardSlugs } from "./boardSlugs";
import { boardMark } from "./BoardMark";
import { ChevronDownIcon, CloseIcon, MilestoneIcon, navIcon } from "../ui/icons";
import { ChevronRightIcon, PlusIcon } from "../ui/panelIcons";
import { Portal } from "solid-js/web";
import { Tooltip } from "../ui/Tooltip";
import { isApiError, newIdempotencyKey } from "../api/client";
import type { ConnectionState } from "../api/sse";
import { type Agent, type AgentRef, type BoardSummary, type Comment, type EstimateScale, type EventEnvelope, type ItemCard, type ItemWritten, type Label, type MilestoneId, MOVE_BOARD_FEATURE, PROJECT_MILESTONES_FEATURE, type Rpc, type StatusCategory, type SubscriptionLevel, type UpdateItemParams } from "../api/types";
import { type DescribeContext, type Described, describeEvent, readChanges } from "../history";
import { historyProgress, mergeFeed, type FeedCache, type FeedEntry } from "../store/feed";
import { groupFeed, stableRows, type FeedGroup as Group, type FeedRow } from "../store/feedGroups";
import { FeedGroup } from "./FeedGroup";
import { ActorTag } from "./ActorTag";
import { recipientIds, type Attachment, type WaitQuestion } from "../api/types";
import { MoreRows, RevisionDiff, Row, type PartContext } from "./Activity";
import { redactText, tokenTableSettled } from "../safeLinks";
import { agentLabel, listAgents } from "../store/agents";
import { canPurgeRevisions, conflictText, errorCode, errorReason, isNotMember, ItemController, type AttachmentTransport, type EditBase, type Related, type StealAsk, type TitleBase } from "../store/itemController";
import { DraftKey } from "../draftKey";
import { hasOutcomeNotes, mentionLabel } from "../mentionOutcome";
import { MentionField, type MentionDirectory } from "./MentionField";
import { addCommentFiles, AttachmentChips, AttachmentPreview, AttachmentsSection, CommentFiles, dragHasFiles, type AttachmentsEnv } from "./Attachments";
import { boardHash, itemHash, movedRoute, parseListedRoute, parseRoute, withAttachment } from "../route";
import { LabelChip } from "./Card";
import { absoluteTime, activeAgo } from "./clock";
import { ago } from "./Inbox";
import { Markdown, MentionText, type MentionNamer } from "./Markdown";
import { PresenceDot, type PresenceUi } from "./Presence";
import { WaitingShell } from "./WaitingShell";
import { CommentSize, commentBytes, MAX_COMMENT_BYTES } from "./commentLimit";
import { LazyRichInput } from "./richInputLazy";
import type { Identity } from "../session";
import { lazyPanel } from "./lazy";
import { estimateLabel, estimatesOn, scalePoints } from "../estimate";
import { afterRowRemoval, dismissPending, onItemAction, restoreItemFocus, type ItemAction, type ItemActionCommand, type ItemActionRequest } from "./itemActions";
import { SectionHeading, SectionRemove } from "./addForm";
import { capped } from "./capped";
import { panelItemRefs } from "../relations";
import { Navigation } from "./Navigation";
import { ItemActionsTrigger, PageHeader, pageSiblings } from "./TaskPage";
import { TaskReference } from "./TaskReference";
import { createToast } from "./Topbar";
import type { PageWalk } from "./itemOpener";
import { loadPropertyMenu, setPanelSurface } from "./properties";
import { queues } from "./properties/queueState";
import type { PropertyKind } from "./properties/model";
import type { PropertyTarget } from "./properties/target";
import { StatusGlyph } from "../ui/StatusGlyph";
import { PriorityIcon, priorityName } from "../ui/Glyph";
import { countEdits, registerDraft } from "../navGuard";
import { allowsBoardSelfJoin, allowsBoardSelfJoinAfterRefusal, boardMembershipGuidance } from "../features";
import "./panelStyles";
import "../styles/properties.css";
import { HiddenDialog, keepFocusOnChange, layerContains } from "../ui/layers";
import { registerShortcut } from "../ui/shortcuts";
import { dueLabel, dueMark, todaySignal } from "../due";
import { replyRoot, THREADS_FEATURE } from "../store/threads";
import { itemOwed, keptThreadUi, Meta, openComposer, releaseThreadUis, resumeReplies, REPLY_KEY, sendOwedFiles, ThreadEntry, trackFiles, type ThreadEnv, type ThreadUi } from "./threadRoot";
import { replaceAddress } from "../egress";
import type { BoardController } from "../store/controller";

export interface TaskRefScope {
  props: Pick<ItemPanelProps, "boardId" | "addressBoard" | "rpc" | "self" | "features" | "member" | "membershipFailed" | "tap" | "onReload" | "onUnauthorized">;
  controller: ItemController | BoardController;
  blocked: Accessor<boolean>;
}

export interface ItemPanelProps {
  number: number;
  /** How many times the view mounted a fresh panel for this route (shown as `data-mount`). */
  mount?: number;
  /** The board's `brd_…` id. */
  boardId: string;
  /** Keep the panel's drafts mounted while its board cannot be loaded. */
  hidden?: boolean;
  boardUnavailable?: boolean;
  retryBoard?: () => Promise<void>;
  membershipConfirmed?: boolean;
  membershipFailed?: boolean;
  retryMembership?: () => void;
  addressBoard?: string;
  routeSlug?: string;
  waitingSlug?: string;
  slug: () => string;
  board: () => Pick<BoardSummary, "id" | "slug" | "name" | "icon" | "color"> | null;
  /** The board view's kind (links to related items stay in it). */
  kind: "task" | "project";
  rpc: Rpc;
  /** The signed-in human. */
  self: string | null;
  /** The board's membership of the signed-in agent: null while unknown. */
  member: Accessor<boolean | null>;
  membershipMark: () => number;
  refusedNotMember: (mark: number) => void;
  /** Whether the signed-in agent is a board admin (`board.roles`): null while unknown or without roles. */
  admin?: Accessor<boolean | null>;
  /** A write was refused for want of the admin role (`forbidden/admin_required`, `conflict/owner_only`). */
  refusedNotAdmin?: (mark: number) => void;
  /** Whether the daemon offers pull-request references (manifest `task.pull_requests`). */
  pullRequests?: boolean;
  /** Whether the daemon offers task dependencies (manifest `task.dependencies`). */
  dependencies?: boolean;
  /** Whether dependencies may be on other boards, with "Blocks" (manifest `task.cross_board_dependencies`). */
  crossBoardDependencies: boolean;
  /** The board's estimate scale: the Estimate row shows while it is on. */
  estimateScale?: () => EstimateScale | undefined;
  /** Whether the daemon has due dates (manifest `item.due`): the Due date row shows. */
  due?: boolean;
  /** Whether the daemon offers free-form item fields (manifest `item.fields`). */
  fields?: boolean;
  /** Whether subscriptions have levels (manifest `item.subscription_levels`). */
  subscriptionLevels?: boolean;
  /** Whether items can wait on someone (manifest `item.waiting`): the panel's "Waiting on" section. */
  waiting?: boolean;
  /** Who the tab is signed in as: the "Waiting on" section is read-only unless `signed-in`. */
  account?: Identity;
  /**
   * Whether the daemon guards ownership (manifest `item.owner_guard`): the
   * owner picker then asks before taking an item from its owner.
   */
  ownerGuard?: boolean;
  /** Whether the daemon parses @mentions (manifest `mentions`): the editors then offer the `@` autocomplete. */
  mentions?: boolean;
  /** The attachment routes, when the daemon has the `attachments` feature (else no attachment UI). */
  attachments?: AttachmentTransport;
  /** Whether the daemon has task relations (manifest `item.relations`): the lazy Relations section. */
  relations?: boolean;
  /** Another board's slug, when known (links to related tasks there). */
  boardSlug?: BoardSlugs;
  /**
   * The daemon's manifest features, read here rather than in the view so
   * the first load stays as small as it is: `item.move_board` shows "Move to
   * board…" in the header, and the dialog reads its own.
   */
  features?: readonly string[] | undefined;
  /** Title search works: the manifest has `item.title_search` and `find_items` (`hasTitleSearch`); without it the pickers take typed references only. */
  titleSearch?: boolean;
  /** The per-board attachment quota (manifest `limits.attachment_board_quota_bytes`), for the move's preview. */
  attachmentQuota?: number | undefined;
  /**
   * The item is on another board now (moved, or opened through an old
   * number's alias): the view follows it to its current route, replacing
   * this one. `slug` is the board's slug when known.
   */
  relocate?: (board: string, number: number, slug?: string) => void;
  /** Subscribes to the board view's accepted moves (their answers, a `cleared_relation`); returns the unsubscribe. */
  onMoved?: (fn: (written: ItemWritten) => void) => () => void;
  join: () => void;
  joining: Accessor<boolean>;
  label: (id: string) => Label | undefined;
  /** Read to track the label catalog. */
  labelsTick: () => void;
  /** The board's label catalog (the labels picker); none: no catalog, the picker offers creation only. */
  labelCatalog?: () => readonly Label[];
  agents: Accessor<Agent[] | undefined>;
  /** The session's presence (manifest feature `presence`): dots on the owner, subscribers and comment authors. */
  presence?: PresenceUi | null;
  /** Subscribes to the board stream's events; returns the unsubscribe. */
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  /** Subscribes to the board view's reloads (after a reset); returns the unsubscribe. */
  onReload: (fn: () => void) => () => void;
  streamState?: Accessor<ConnectionState>;
  close: () => void;
  /**
   * How the item shows: `page`, the full task page over the view (a
   * central lane and a sticky properties gutter), or `peek`, the side panel
   * (`Space`). The two share every section; only the layout differs. `pane`:
   * the page's layout inside a view's main panel (the "Waiting on you" view),
   * which places it and keeps the focus where it is on mount.
   */
  layout?: "page" | "peek" | "pane";
  /** Gets the panel's count of writes and uploads in flight (a view that waits for them to end before it moves on). */
  busy?: (count: () => number) => void;
  /** The view the page came from, walked by previous and next ("3 / 89"). */
  walk?: PageWalk;
  /** Opens this item as the full page (the peek's expand button). */
  expand?: () => void;
  /** Told when the panel is up and gone, so the view goes inert under the page only then. */
  shown?: (up: boolean) => void;
  /** Called once when the item is deleted (the view closes the panel with a notice). */
  deleted: (ref: string) => void;
  /** Called once when the daemon's store changed under a reload: the view mounts a fresh panel. */
  remount: () => void;
  onUnauthorized: () => void;
}

const KIND_NAME: Record<string, string> = { task: "Task", project: "Project" };

const ProjectPage = lazyPanel(() => import("./ProjectPage").then((m) => m.ProjectPage), "the project page");

/** The peek's "Open as full page" glyph (here, not in ui/icons.tsx, which is in the first load). */
const ExpandIcon = (): JSX.Element => navIcon("M9 3h4v4M7 13H3V9");


/** The agent list as the last panel re-read it, and when (`performance.now()`): shared by every panel. */
const freshAgents: { list: Agent[] | undefined; at: number; pending?: Promise<Agent[] | undefined> } = { list: undefined, at: Number.NEGATIVE_INFINITY };
/** Actor ids the agent list did not hold when a badge asked: each re-reads the list once, for every panel. */
const missedActors = new Set<string>();
/** The agent-list read in flight, and the one that waits to run after it (`rereadAgents`). */
const agentReads: { current?: Promise<Agent[] | undefined>; next?: Promise<Agent[] | undefined> } = {};

/**
 * Re-reads the agent list for every panel (`freshAgents`). Reads run one at a
 * time, so their replies land in order and an older list never replaces a
 * newer one. A read asked for while one is in flight runs after it (the one
 * in flight can have started before the agent registered); every ask in that
 * wait shares it.
 */
function rereadAgents(rpc: Rpc): Promise<Agent[] | undefined> {
  if (agentReads.next) return agentReads.next;
  const start = (): Promise<Agent[] | undefined> => {
    freshAgents.at = performance.now();
    const read = listAgents(rpc).then(
      (list) => {
        freshAgents.list = list;
        return list;
      },
      () => undefined,
    );
    agentReads.current = read;
    freshAgents.pending = read;
    void read.then(() => {
      if (agentReads.current === read) agentReads.current = undefined;
    });
    return read;
  };
  if (agentReads.current === undefined) return start();
  const next = agentReads.current.then(() => {
    agentReads.next = undefined;
    return start();
  });
  agentReads.next = next;
  freshAgents.pending = next;
  return next;
}

export function ItemPanel(props: ItemPanelProps): JSX.Element {
  const [joinRefused, setJoinRefused] = createSignal(false);
  const requiresGrant = !allowsBoardSelfJoin(props.features);
  const selfJoinAllowed = (): boolean => !joinRefused() && !requiresGrant;
  const ref = `${props.boardId}#${props.number}`;
  const boardBlocked = (): boolean => !!props.hidden || !!props.boardUnavailable;
  const hidden = (): boolean => boardBlocked() || (track(), controller.revalidating);
  const readOnly = (): boolean => props.member() === false;
  const controller = new ItemController(props.rpc, ref, props.boardId, { attachments: props.attachments, requiresGrant, writesBlocked: hidden, readOnly });
  createEffect(() => {
    if (boardBlocked()) controller.suspendForRevalidation();
  });
  const store = controller.store;
  const [tick, setTick] = createSignal(0, { equals: false });
  /** Writes in flight: each runs its whole submission (a comment and then its files) before it settles. */
  const [writing, setWriting] = createSignal(0);
  props.busy?.(() => writing() + controller.uploadCount);
  const beginWrite = (): (() => void) => {
    setWriting((n) => n + 1);
    return () => void setWriting((n) => n - 1);
  };
  const [now, setNow] = createSignal(Date.now());
  const [notice, setNotice] = createSignal<string | null>(null);
  const [retrying, setRetrying] = createSignal(false);
  const track = (): void => void tick();
  const offStore = store.subscribe(() => setTick(0));
  const offTap = props.tap((event) => controller.applyEvent(event));
  const offMoved = props.onMoved?.((written) => controller.applyMoved(written.item, written.cursor, written.cleared_relation));
  /**
   * Runs a load (the first, a reload, or Retry). A failure recorded as
   * `loadError` shows the error view until a later load succeeds.
   */
  const runLoad = async (): Promise<void> => {
    if (boardBlocked()) return;
    try {
      await controller.load();
    } catch (error: unknown) {
      if (isApiError(error) && error.code === "unauthorized") return props.onUnauthorized();
      if (controller.loadError === null && !controller.isDisposed) setNotice("Could not refresh this item; it may be out of date.");
    }
  };
  const offReload = props.onReload(() => void runLoad());
  const retry = (): void => {
    if (retrying()) return;
    setRetrying(true);
    const read = props.boardUnavailable ? props.retryBoard ?? runLoad : runLoad;
    void read().catch(() => undefined).finally(() => setRetrying(false));
  };
  // Another board's dependency or dependent rows (their changes never reach
  // this board's stream) re-read on this clock while the page is visible,
  // and when the window regains focus or visibility.
  const timer = setInterval(() => {
    setNow(Date.now());
    if (document.visibilityState !== "hidden") controller.refreshCrossBoard();
  }, 30_000);
  const refreshCrossBoard = (): void => {
    if (document.visibilityState !== "hidden") controller.refreshCrossBoard();
  };
  window.addEventListener("focus", refreshCrossBoard);
  document.addEventListener("visibilitychange", refreshCrossBoard);
  // The board view reads the agent list once; a panel opened later re-reads it (at most once a
  // minute, for every panel: `freshAgents`), so mentions and chips show a renamed display name,
  // a changed harness or a disabled agent as they are now (#56 gate follow-up).
  const [fresh, setFresh] = createSignal<Agent[] | undefined>(freshAgents.list);
  if (props.mentions && performance.now() - freshAgents.at > 60_000) void rereadAgents(props.rpc);
  // A read in flight (this panel's, or one another panel started a moment ago) brings its list
  // here too, so no panel keeps the stale one.
  void freshAgents.pending?.then((list) => list !== undefined && setFresh(list));
  /** The newest agent list: the panel's re-read, else the board view's. */
  const agents = (): Agent[] | undefined => fresh() ?? props.agents();
  /** Mentions show the agent's current display name (else its handle) from the pickers' agent list. */
  const agentsById = createMemo(() => new Map((agents() ?? []).map((agent) => [agent.id, agent])));
  const namer: MentionNamer = (agent) => mentionLabel(agent, agentsById().get(agent.id));
  /**
   * The actor badges' agent, from the newest list. An actor the list
   * does not hold (an agent registered after the list was read) re-reads the
   * list once per id (after any read in flight), so its badge comes in; an
   * id that never resolves (the local administrator) asks only once, unless
   * the read fails.
   */
  const actorAgent = (id: string): Agent | undefined => {
    const agent = agentsById().get(id);
    if (agent === undefined && agents() !== undefined && !missedActors.has(id)) {
      missedActors.add(id);
      void rereadAgents(props.rpc).then((list) => {
        if (list === undefined) missedActors.delete(id);
        else if (!controller.isDisposed) setFresh(list);
      });
    }
    return agent;
  };
  // The `@` autocomplete (it reads the board's members when first used).
  const directory: MentionDirectory | undefined = props.mentions
    ? {
        agents,
        rpc: props.rpc,
        boardId: props.boardId,
        // Phase 14's dot from the session's presence cache (nothing without `presence`).
        presence: (agent) => <PresenceDot ui={props.presence ?? null} agent={agent} />,
        // The same cache as data, for the rich input's chips.
        presenceOf: (agent) => (props.presence ? (props.presence.get(agent.id) ?? agent.presence) : undefined),
      }
    : undefined;
  const boardSlug: BoardSlugs = props.boardSlug ?? (() => undefined);
  let reportedDeleted = false;
  let reportedReplaced = false;
  onCleanup(() => {
    offStore();
    offTap();
    offMoved?.();
    offReload();
    clearInterval(timer);
    window.removeEventListener("focus", refreshCrossBoard);
    document.removeEventListener("visibilitychange", refreshCrossBoard);
    controller.dispose();
    if (relocated) attachEnv.setNotice(notice());
  });

  void runLoad();
  /** The "Move to board…" dialog is open. */
  const [moving, setMoving] = createSignal(false);

  const unavailable = (): boolean => {
    track();
    const error = controller.loadError;
    return props.boardUnavailable || (error !== null && (controller.revalidating || (requiresGrant && errorCode(error) === "not_found")));
  };
  const blocked = createMemo(() => hidden() || unavailable());
  const writeFrozen = (): boolean => blocked() || readOnly() || reloading();
  const refs = { props, controller, blocked };
  const loadFailed = (): string | null => {
    track();
    const error = controller.loadError;
    if (unavailable()) return props.boardUnavailable || errorCode(error) === "not_found"
      ? `This item is unavailable. ${boardMembershipGuidance("", false)}`
      : "This item is unavailable.";
    if (error === null || error === undefined) return null;
    return errorCode(error) === "not_found" ? `There is no item #${props.number} on this board.` : "Could not load this item.";
  };

  const card = (): ItemCard | null => {
    track();
    return store.card;
  };
  // The task's sub-task counters, held by the item store by seq (a read, then
  // `item_counters`; events before the first read are replayed after it). The Sub-tasks chunk
  // loads only for a task with sub-tasks, or once the user starts to add one: a task open
  // without sub-tasks fetches nothing more (the typical-open budget, #133).
  const subTaskCounts = (): { total: number; open: number | undefined } => {
    track();
    return store.subTaskCounts;
  };
  const hasSubTasks = (): boolean => subTaskCounts().total > 0;
  const [addingSubTask, setAddingSubTask] = createSignal(false);
  // Once loaded, the block stays: a last child that goes away never drops a title being typed.
  const subTasksOn = createMemo((shown) => shown || hasSubTasks() || addingSubTask(), false);
  const addressBoard = (): string => props.addressBoard ?? props.slug();
  const itemRef = createMemo(() => panelItemRefs(props.slug(), props.number).label);
  /** The full task page rather than the side panel (the peek); `pane` is the page's layout inside a view. */
  const page = (): boolean => props.layout === "page" || props.layout === "pane";
  /** Previous and next in the view the page came from (only while it is the page). */
  const siblings = props.walk === undefined ? undefined : pageSiblings({ ...props.walk, key: () => (page() ? (props.walk?.key() ?? null) : null) });
  const copyToast = createToast("status");
  onCleanup(copyToast.dispose);
  createEffect(() => { if (blocked()) copyToast.dispose(); });
  const streamLive = createMemo(() => props.streamState?.() === "live");
  const liveGeneration = createMemo<number>((generation) => streamLive() ? generation + 1 : generation, 0);
  const related = (id: () => string | undefined): Accessor<Related | null | undefined> => () => {
    track();
    const key = id();
    return key ? controller.relatedItem(key, liveGeneration()) : undefined;
  };
  const parentItem = related(() => card()?.parent_id);
  const projectItem = related(() => card()?.project_id);
  const projectFallback = (): string => !card()?.project_id ? "No project" : projectItem() === undefined ? "Loading project…" : "Project unavailable";
  const crumb = (): { text: string; href?: string } | undefined => {
    const c = card();
    if (!c) return;
    const kind = c.parent_id ? "task" : "project";
    const item = c.parent_id ? parentItem() : c.project_id ? projectItem() : undefined;
    if (item?.board_id === c.board_id && item.board_id === props.boardId) {
      return { text: `#${item.number} ${item.title}`, href: itemHash(addressBoard(), kind, item.number) };
    }
    return c.parent_id ? { text: "Parent task" } : undefined;
  };
  const timeline = (): number => {
    track();
    return controller.timeline;
  };
  const reloading = (): boolean => {
    track();
    return controller.reloading;
  };

  // Follow the task to another board: moved here or elsewhere (its card
  // arrives on the departure row or the move's answer), or opened by an old
  // number (`get_item` resolved the alias). Once: the view replaces the route.
  /** Board slugs a move from this panel named (its answer may land before the dialog hears it). */
  const movedSlugs = new Map<string, string>();
  let relocated = false;
  let discarded: string[] | null = null;
  let autoLeft: string | null = null;
  let uploadNotice: string | null = null;
  const itemKey = (): string => `${props.self ?? ""}\n${store.storeId ?? ""}\n${store.id ?? ""}\n`;
  const uploading = (): boolean => controller.uploadCount > 0 || (store.id !== null && itemOwed(itemKey()));
  const onAutoLeave = (): void => {
    autoLeft = itemRef();
    discarded ??= [];
    if (uploadNotice) attachEnv.setNotice(uploadNotice);
  };
  window.addEventListener("board:leave-settled", onAutoLeave);
  onCleanup(() => window.removeEventListener("board:leave-settled", onAutoLeave));
  onCleanup(registerDraft("attachments", uploading, "leave", () => {
    discarded = [];
    controller.cancelUploads();
    if (store.id !== null) itemOwed(itemKey(), true);
  }));
  createEffect(() => {
    const c = card();
    // Current only when both the board and the number match: an old number
    // on the task's own board (it moved away and back) redirects too.
    const to = c === null ? null : movedRoute(c, props.boardId, props.number);
    if (to === null || relocated || props.relocate === undefined) return;
    relocated = true;
    props.relocate(to.board, to.number, movedSlugs.get(to.board) ?? props.boardSlug?.(to.board));
  });

  createEffect(() => {
    track();
    if (!reportedDeleted && location.hash.startsWith("#/favorites/") && errorCode(controller.loadError) === "not_found") {
      reportedDeleted = true;
      props.close();
    }
    if (store.deleted && !reportedDeleted) {
      reportedDeleted = true;
      props.deleted(itemRef());
    }
    if (controller.replaced && !reportedReplaced) {
      reportedReplaced = true;
      props.remount();
    }
  });

  /** Reports a failed write: a non-member gets the join prompt, a 403 the app's toast. */
  const fail = (what: string, mark: number, tell: (text: string) => void = setNotice) => (error: unknown): void => {
    if (isApiError(error) && error.code === "unauthorized") return props.onUnauthorized();
    if (isNotMember(error)) {
      props.refusedNotMember(mark);
      setJoinRefused(!allowsBoardSelfJoinAfterRefusal(selfJoinAllowed(), error));
      tell(boardMembershipGuidance(`Join this board to ${what}.`, selfJoinAllowed()));
      return;
    }
    if (errorReason(error) === "admin_required" || errorReason(error) === "owner_only") props.refusedNotAdmin?.(mark);
    if (errorCode(error) === "forbidden") {
      if (tell !== setNotice) tell("Not allowed.");
      return;
    }
    tell(`Could not ${what}: ${conflictText(error) ?? (error instanceof Error ? error.message : "error")}`);
  };
  /** Runs a write with the busy flag and error reporting. */
  const write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>, tell?: (text: string) => void): Promise<boolean> => {
    if (writeFrozen()) return Promise.resolve(false);
    const mark = props.membershipMark();
    setNotice(null);
    if (!uploading()) uploadNotice = null;
    busy(true);
    const done = beginWrite();
    return run()
      .then(
        () => true,
        (error: unknown) => {
          const readAgain =
            (errorCode(error) === "conflict" && (errorReason(error) === "version_mismatch" || errorReason(error) === "task_project_changed"))
            || (isApiError(error) && error.details?.read_first === true);
          if (tell && readAgain) {
            if (errorCode(error) === "conflict" && errorReason(error) === "version_mismatch") tell("Change not saved. The item changed meanwhile.");
            else fail(what, mark, tell)(error);
            return controller.repull().then(() => false);
          }
          fail(what, mark, tell)(error);
          return false;
        },
      )
      .finally(() => {
        busy(false);
        done();
      });
  };

  const clicks = new Map<string, Attachment>();
  let opener: HTMLElement | undefined;
  const addressedFile = (): string | null | undefined => {
    const waiting = props.layout === "pane";
    const route = !waiting && parseRoute(location.hash);
    if (route) {
      if (route.item === props.number && (route.slug === addressBoard() || route.slug === props.routeSlug) && route.kind === props.kind) return route.attachment ?? null;
      return;
    }
    const listed = parseListedRoute(location.hash);
    if (waiting && listed?.view !== "waiting") return;
    const item = listed?.item;
    return item?.number === props.number && item.slug === (props.waitingSlug ?? addressBoard()) ? item.attachment ?? null : undefined;
  };
  let linked = controller.attachmentsEnabled ? addressedFile() ?? null : null;
  const [request, setRequest] = createSignal(linked ?? "", { equals: false });
  const address = (id: string | null, explicit = false): void => {
    if (!explicit && (linked === id || linked !== addressedFile())) return;
    linked = id;
    replaceAddress(history.state, location.search + withAttachment(location.hash, id));
  };
  const closePreview = (focus: boolean): void => {
    address(null);
    clicks.clear();
    setRequest("");
    if (focus && addressedFile() === null && !blocked()) (opener?.isConnected ? opener : panel)?.focus({ preventScroll: true });
    opener = undefined;
  };
  const onHash = (): void => {
    const file = addressedFile();
    if (!controller.attachmentsEnabled || file === undefined) return;
    linked = file;
    if (linked) setRequest(linked);
    else closePreview(!!document.activeElement?.closest(".preview, .preview-divider"));
  };
  window.addEventListener("hashchange", onHash);
  onCleanup(() => window.removeEventListener("hashchange", onHash));
  createEffect(() => {
    if ((unavailable() || (!store.id && controller.loadError)) && request()) closePreview(false);
  });

  /** The attachment views' needs: the notice, and the panel's own wording of refusals. */
  const attachEnv: AttachmentsEnv = {
    controller,
    paths: props.features?.includes("attachment.paths"),
    track,
    now,
    self: props.self,
    admin: () => props.admin?.() === true,
    setNotice: (text) => {
      if (text && (relocated || discarded)) {
        uploadNotice = null;
        if (discarded) discarded.push(text);
        const body = discarded ? discarded.join(" ") : text;
        navigation?.notify(autoLeft ? `${autoLeft}: ${body}` : body);
      } else {
        discarded = null;
        autoLeft = null;
        uploadNotice = text ? (uploadNotice ? `${uploadNotice} ${text}` : text) : null;
        setNotice(uploadNotice);
        if (!uploading()) uploadNotice = null;
      }
    },
    handled: (error) => {
      if (isApiError(error) && error.code === "unauthorized") {
        props.onUnauthorized();
        return true;
      }
      if (isNotMember(error)) {
        props.refusedNotMember(props.membershipMark());
        setJoinRefused(!allowsBoardSelfJoinAfterRefusal(selfJoinAllowed(), error));
        attachEnv.setNotice(boardMembershipGuidance("Join this board to attach files.", selfJoinAllowed()));
        return true;
      }
      // The app shows its "Not allowed" toast for a 403.
      return errorCode(error) === "forbidden";
    },
    preview: (attachment, button) => {
      opener = button ?? (document.activeElement instanceof HTMLElement ? document.activeElement : panel);
      clicks.set(attachment.id, attachment);
      setRequest(attachment.id);
    },
    dismissPreview: () => {
      if (!request()) return false;
      closePreview(true);
      return true;
    },
  };
  /** A file dropped outside the Attachments section is not opened in place of the board. */
  const onPanelDrag = (e: DragEvent): void => {
    if (!props.attachments || !dragHasFiles(e)) return;
    e.preventDefault();
    if (e.dataTransfer) e.dataTransfer.dropEffect = "none";
  };

  let panel: HTMLElement | undefined;
  keepFocusOnChange(readOnly, (element) => panel?.contains(element) === true || layerContains('[data-testid="item-actions-menu"]', element),
    () => blocked() ? undefined : panel);
  // Focus moves into the panel, so Escape and Tab work from there.
  onMount(() => {
    props.shown?.(true);
    if (props.layout !== "pane") panel?.focus();
  });
  onCleanup(() => props.shown?.(false));
  // A change of layout (the peek's Open) replaces the header that held the focus: it goes back to
  // the panel, so Escape and Tab still work.
  createEffect(
    on(
      page,
      () =>
        queueMicrotask(() => {
          if (panel !== undefined && !panel.contains(document.activeElement)) panel.focus();
        }),
      { defer: true },
    ),
  );
  const onKeyDown = (e: KeyboardEvent): void => {
    // Enter on the peek itself opens the full page.
    if (e.key === "Enter" && e.target === panel && !page() && props.expand !== undefined && !e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey) {
      e.preventDefault();
      props.expand();
      return;
    }
    if (e.key !== "Escape" || e.defaultPrevented || e.isComposing || e.repeat) return;
    const target = e.target;
    // A field keeps its Escape, the rich comment input (contenteditable) too, and so does an open
    // title or description editor's Save or Cancel (`data-draft`): closing would lose its draft.
    if (target instanceof HTMLElement && (target.isContentEditable || target.closest("textarea, input, select, [contenteditable], [data-draft]") !== null)) return;
    e.preventDefault();
    if (requestedAction()) return action.clear();
    if (attachEnv.dismissPreview() || attachEnv.clearSearch?.()) return;
    props.close();
  };

  const navigation = useContext(Navigation);
  createEffect(() => {
    if (props.layout === "page" && ((!blocked() && card()) || loadFailed())) navigation?.loadBoards();
  });
  const inbox = navigation?.favoritesInbox;
  const refreshing = (): JSX.Element => (
    <Show when={reloading()}>
      <span class="muted" role="status" data-testid="item-reloading">Refreshing…</span>
    </Show>
  );
  const favoriteButton = (): JSX.Element => (
    <Show when={inbox && props.self && !blocked() && !store.deleted && card()?.id} keyed>
      {(item) => <FavoriteButton item={item} inbox={inbox!}
        disabled={reloading() || moving() || writing() > 0} notify={setNotice} />}
    </Show>
  );
  const [requestedAction, setAction] = createSignal<ItemActionCommand>();
  const action = { current: requestedAction, clear: () => { setAction(undefined); } };
  createEffect(() => { if (writeFrozen()) action.clear(); });
  let moveOpener: HTMLElement | undefined;
  const moveEnabled = () => props.features?.includes(MOVE_BOARD_FEATURE) === true;
  const [pickerReset, resetPicker] = createSignal(0, { equals: false });
  const queued = (): boolean => {
    const id = card()?.id;
    return id !== undefined && Array.from(queues().get(id)?.picks().values() ?? []).some((pick) => pick.version === undefined);
  };
  const actions = {
    parentWaiting: queued,
    disabled: () => !readOnly() && writing() > 0,
    beforeOpen: () => { resetPicker(0); },
    available(id: ItemAction): boolean {
      if (writeFrozen() || writing() || moving() || !card()) return false;
      if (id === "links") return true;
      if (id === "fields") return props.fields === true;
      if (card()?.kind !== "task") return false;
      if (id === "move") return moveEnabled();
      if (id === "prs") return props.pullRequests === true;
      if (id === "deps") return props.dependencies === true;
      return id === "parent" || props.relations === true;
    },
    act(id: ItemAction, trigger: HTMLElement): void {
      if (!trigger.isConnected || !actions.available(id) || (id === "parent" && queued())) return;
      if (id !== "move") return void setAction({ id, trigger });
      action.clear();
      moveOpener = trigger;
      props.labelsTick();
      setMoving(true);
    },
    failed: () => setNotice("Could not load the menu. Try again."),
  };
  return (
    <aside
      class="panel item-panel"
      classList={{ "item-page": page() }}
      hidden={props.hidden}
      id="item-panel"
      data-layout={props.layout ?? "peek"}
      ref={panel}
      tabindex="-1"
      data-testid="item-panel"
      data-item={props.number}
      data-mount={props.mount ?? 0}
      data-timeline={timeline()}
      data-reloading={reloading() ? "true" : "false"}
      data-loaded={card() && !blocked() ? "true" : "false"}
      aria-labelledby={unavailable() ? "item-unavailable" : hidden() ? "item-revalidation" : "item-title"}
      onKeyDown={onKeyDown}
      onDragOver={onPanelDrag}
      onDrop={onPanelDrag}
    >
      <div class="item-content">
      <Show
        when={page()}
        fallback={
        <header class="panel-head">
          <span class="item-ref" data-testid="item-ref" title={itemRef()}>
            {itemRef()}
          </span>
          {refreshing()}
          <Show when={!blocked() && card()}>{(c) => <span class="item-kind">{KIND_NAME[c().kind] ?? c().kind}</span>}</Show>
          <span class="spacer" />
          {favoriteButton()}
          <Show when={!writeFrozen() && card()}><ItemActionsTrigger {...actions} /></Show>
          <Show when={props.expand}>
            {(expand) => <IconButton size="sm" label="Open as full page" shortcut="Enter" icon={ExpandIcon} testid="item-expand" onClick={() => expand()()} />}
          </Show>
          <IconButton size="sm" label="Close item" shortcut="Escape" icon={CloseIcon} testid="item-close" onClick={() => props.close()} />
        </header>
        }
      >
        <PageHeader
          slug={blocked() ? "" : props.slug()}
          board={blocked() ? null : props.board()}
          addressBoard={props.addressBoard}
          boardHref={boardHash(addressBoard(), props.kind)}
          blocked={blocked()}
          middle={blocked() || !card() ? undefined : props.kind === "project"
            ? { text: "Projects", href: boardHash(addressBoard(), "project") } : crumb() ?? { text: projectFallback() }}
          title={blocked() ? "" : card()?.title ?? ""}
          kind={props.kind}
          number={props.number}
          siblings={blocked() ? null : siblings?.() ?? null}
          close={() => props.close()}
          actions={actions}
          notify={(text, ok) => { if (!blocked()) (ok ? copyToast.notify : setNotice)(text); }}
        >
          {refreshing()}
          {favoriteButton()}
        </PageHeader>
      </Show>
      <div class="panel-body item-body">
        <Show when={!blocked() && notice()}>
          {(text) => (
            <p class="notice error item-notice" role="alert" data-testid="item-notice">
              {redactText(text())}
            </p>
          )}
        </Show>
        <Show when={!unavailable() && readOnly()}>
          <Notice testid="item-join" actions={
            <Show when={selfJoinAllowed() && !moving()}>
              <Button variant="primary" size="sm" busy={props.joining()} onClick={() => props.join()}>
                {props.joining() ? "Joining…" : "Join board"}
              </Button>
            </Show>
          }>
            You haven't joined this board.{" "}
            {boardMembershipGuidance(recipientIds(card()).includes(props.self ?? "") ? "Join this board to answer." : "Join to edit, comment on or subscribe to this item.", selfJoinAllowed())}
          </Notice>
        </Show>
        <Show when={!boardBlocked() && props.membershipFailed}>
          <p class="notice error" role="status" data-testid="membership-error">
            Couldn't check your membership of this board.{" "}
            <Button variant="link" size="sm" testid="membership-retry" onClick={() => props.retryMembership?.()}>
              Retry
            </Button>
          </p>
        </Show>
        <Show when={hidden() && !boardBlocked() && !loadFailed()}>
          <p class="muted" id="item-revalidation" role="status">Checking item access…</p>
        </Show>
        <Show when={loadFailed()}>
          {(text) => (
            <div class="item-missing" data-testid="item-missing" role={unavailable() ? "alert" : undefined}>
              <p class="muted" id={unavailable() ? "item-unavailable" : undefined}>{redactText(text())}</p>
              <Button variant="secondary" size="sm" testid="item-retry" busy={unavailable() && retrying()} disabled={!unavailable() && retrying()} onClick={retry}>
                {!unavailable() && retrying() ? "Loading…" : "Retry"}
              </Button>
            </div>
          )}
        </Show>
        <HiddenDialog.Provider value={blocked}>{<Switch>
          <Match when={!card() && !hidden() && !loadFailed()}>
            <Show when={props.board()}>{(board) => <span class="prop-row" data-testid="item-board">{boardMark(board())}<span>{redactText(board().name)}</span></span>}</Show>
            <p class="muted">Loading…</p>
          </Match>
          <Match when={card()}>
            {(c) => {
              const title = <Title card={c()} controller={controller} track={track} write={write} frozen={writeFrozen} directory={directory} namer={namer} />;
              /** A project's page: its own chunk adds tabs and gutter sections around this body. */
              const projectPage = (): boolean => page() && c().kind === "project";
              const fields = <Fields action={action} queued={queued} pickerReset={pickerReset} project={projectItem} projectFallback={projectFallback} parent={parentItem} canMove={() => !readOnly() && moveEnabled()}
                move={(trigger) => actions.act("move", trigger)} card={c()} props={props} controller={controller} track={track} blocked={blocked} frozen={writeFrozen} agentsById={agentsById} addressBoard={addressBoard} write={write} now={now} notify={setNotice} report={(what, error) => fail(what, props.membershipMark())(error)} />;
              const waiting = (
                <Show when={props.waiting}>
                  <WaitingShell
                    controller={controller}
                    retry={retry}
                    track={track}
                    write={write}
                    beginWrite={beginWrite}
                    agents={props.agents}
                    rpc={props.rpc}
                    presence={props.presence}
                    self={props.self}
                    account={props.account ?? "signed-in"}
                    readOnly={readOnly()}
                    forceClear={props.member() === true && props.membershipConfirmed === true && !props.membershipFailed}
                    now={now}
                    directory={directory}
                    features={props.features}
                    openAttachment={(id) => {
                      const file = controller.store.attachments.all.find((a) => a.id === id);
                      if (file === undefined || !controller.attachmentsEnabled) return false;
                      attachEnv.preview(file);
                      return true;
                    }}
                  />
                </Show>
              );
              const top = [title, waiting];
              // Once loaded, a section keeps its add form and draft mounted.
              const task = () => c().kind === "task";
              const show = (on: () => boolean, id: ItemAction, needed: () => boolean, other?: ItemAction): Accessor<boolean> =>
                createMemo((shown) => {
                  if (!on()) return false;
                  if (shown) return true;
                  track();
                  const r = requestedAction()?.id;
                  return r === id || (other !== undefined && r === other) || needed();
                }, false);
              const showPrs = show(() => !!props.pullRequests && task(), "prs", () => !!c().pull_requests?.length);
              const showDeps = show(() => !!props.dependencies && task(), "deps", () => !!(store.dependencies.length || store.dependents.length));
              const showRelations = show(() => !!props.relations && task(), "relate", () => {
                const lists = store.relations;
                return !!(lists.duplicateOf ?? c().duplicate_of) || !!(lists.duplicates.length || lists.related.length);
              }, "duplicate");
              const showFields = show(() => !!props.fields, "fields", () => Object.keys(c().fields ?? {}).length > 0);
              const showLinks = show(() => true, "links", () => store.links.length > 0);
              const section = (on: Accessor<boolean>, C: typeof Dependencies) => (
                <Show when={on()}>
                  <C {...props} action={action} controller={controller} track={track} write={write} frozen={writeFrozen} readOnly={readOnly}
                    boardSlug={boardSlug} crossBoard={props.crossBoardDependencies} />
                </Show>
              );
              const description = <Description controller={controller} track={track} write={write} frozen={writeFrozen} setNotice={setNotice} directory={directory} namer={namer} refs={refs} />;
              // The task's sub-tasks, under the description (a lazy chunk of its own).
              const subTasks = (
                <Show when={task()}>
                  <Show
                    when={subTasksOn()}
                    fallback={
                      // No sub-tasks: a light row in the panel's chunk; the block loads on "Add sub-task".
                      <div class="section-head" data-testid="subtasks-section" data-light="">
                        <span class="spacer" />
                        <Button size="sm" testid="subtasks-add" disabled={writeFrozen()} onClick={() => setAddingSubTask(true)}>
                          Add sub-task
                        </Button>
                      </div>
                    }
                  >
                    <SubTasksSection
                      startAdding={addingSubTask()}
                      counts={subTaskCounts}
                      parent={c}
                      boardId={props.boardId}
                      slug={props.slug}
                      boardSlug={boardSlug}
                      controller={controller}
                      track={track}
                      rpc={props.rpc}
                      self={props.self}
                      labelCatalog={props.labelCatalog}
                      labelsTick={props.labelsTick}
                      agents={props.agents}
                      presence={props.presence}
                      tap={props.tap}
                      onReload={props.onReload}
                      href={(num) => itemHash(addressBoard(), "task", num)}
                      frozen={writeFrozen}
                      blocked={blocked}
                      notify={setNotice}
                    />
                  </Show>
                </Show>
              );
              const attachments = (
                <Show when={controller.attachmentsEnabled}>
                  <AttachmentsSection env={attachEnv} frozen={reloading} readOnly={readOnly()} />
                </Show>
              );
              const activity = <Activity controller={controller} track={track} blocked={blocked} write={write} now={now} props={props} directory={directory} namer={namer} refs={refs} agent={actorAgent} attach={controller.attachmentsEnabled ? attachEnv : undefined} />;
              const body = <>{description}{subTasks}{attachments}</>;
              // One DOM for both layouts, in the page's reading order: the peek shows the same
              // containers as a single column (`display: contents`), so expanding a peek moves no
              // node, and the visual order is the DOM's for Tab and screen readers.
              // `extra` adds gutter sections; `lane` adds activity or tab panels; `overview` wraps the body for the project page.
              const grid = (extra?: JSX.Element, lane?: JSX.Element, pageTop?: JSX.Element, overview?: (body: JSX.Element) => JSX.Element): JSX.Element => (
                <div class="page-grid" hidden={blocked()}>
                  {pageTop}
                  {/* Linear's sidebar: pull requests pinned first, then the properties and the relationships. */}
                  <section class="page-gutter" data-testid="page-gutter" aria-label="Properties">
                    {section(showPrs, PullRequests)}
                    {fields}
                    {section(showDeps, Dependencies)}
                    {section(showRelations, RelationsSection)}
                    {section(showFields, ItemFields)}
                    {section(showLinks, ItemLinks)}
                    {extra}
                  </section>
                  <div class="page-lane" data-testid="page-lane">
                    {overview ? overview(body) : body}
                    {lane}
                  </div>
                </div>
              );
              return (
                <Show when={projectPage()} fallback={grid(undefined, activity, <div class="page-top">{top}</div>)}>
                  <ProjectPage
                    panel={props}
                    hidden={blocked}
                    project={c}
                    agent={(id) => agentsById().get(id)}
                    statuses={() => {
                      track();
                      return controller.statuses();
                    }}
                    grid={grid}
                    top={top}
                    activity={activity}
                    refreshComments={runLoad}
                  />
                </Show>
              );
            }}
          </Match>
        </Switch>}</HiddenDialog.Provider>
      </div>
      </div>
      <Show when={moving() ? card() : null}>
        {(c) => (
          // On the body, above the panel (its own stacking context), like the other dialogs.
          <Portal>
            <LazyMoveBoardDialog
              hidden={blocked()}
              readOnly={readOnly()}
              join={selfJoinAllowed() ? props.join : undefined}
              joining={props.joining()}
              rpc={props.rpc}
              features={props.features}
              card={c}
              boardId={props.boardId}
              itemRef={itemRef}
              status={() => {
                track();
                const current = card();
                return current === null ? undefined : controller.statusInfo(current.status_id);
              }}
              label={(id) => {
                props.labelsTick();
                return props.label(id);
              }}
              agents={props.agents}
              self={props.self}
              attachmentSizes={() => {
                track();
                if (!controller.attachmentsEnabled) return [];
                const list = store.attachments;
                return list.complete ? list.all.map((a) => a.size) : undefined;
              }}
              quota={props.attachmentQuota}
              move={(move, key) => {
                movedSlugs.set(move.toBoard, move.toSlug);
                return controller.moveBoard(move, key);
              }}
              onMoved={() => setMoving(false)}
              onCancel={() => setMoving(false)}
              restoreFocus={() => {
                if (!panel?.isConnected || blocked()) return;
                (moveOpener?.isConnected && !moveOpener.matches(":disabled") ? moveOpener : panel).focus();
              }}
              onUnauthorized={props.onUnauthorized}
            />
          </Portal>
        )}
      </Show>
      <Show when={controller.attachmentsEnabled && !!request()}>
        <AttachmentPreview env={attachEnv} clicks={clicks} request={request} opener={() => opener} blocked={blocked} address={address} close={closePreview} />
      </Show>
      {!blocked() && copyToast.view()}
    </aside>
  );
}

/** "Move to board…" (phase 17), its own chunk: loaded the first time the dialog opens. */
const FavoriteButton = lazyPanel(() => import("./FavoriteButton").then((module) => module.default), "favorite");
const LazyMoveBoardDialog = lazyPanel(() => import("./MoveBoardDialog").then((m) => m.default), "the move dialog");
const loadStealConfirm = () => import("./StealConfirm").then((module) => module.StealConfirm);
const StealConfirm = lazyPanel(loadStealConfirm, "the owner confirmation");

type Write = (what: string, busy: (value: boolean) => void, run: () => Promise<unknown>, tell?: (text: string) => void) => Promise<boolean>;

/** What a save did not do with its mentions (unresolved names, agents not subscribed): shown, never blocking. */
function MentionNotes(p: { notes: readonly string[] }): JSX.Element {
  return (
    <Show when={p.notes.length > 0}>
      <div class="notice mention-notes" role="status" data-testid="mention-notes">
        {/* Notes name agents (`@handle`): no token. */}
        <For each={p.notes}>{(note) => <div>{redactText(note)}</div>}</For>
      </div>
    </Show>
  );
}

/**
 * The item's title with its mentions, and the inline title editor: Rename
 * opens it, Enter or Save saves with the card's
 * `if_version`, Escape or Cancel leaves it. A version conflict re-reads the
 * item and retries once when only another field changed; otherwise it shows
 * the newer title and keeps the draft (saving again replaces it).
 */
/** The Relations section (phase 16), its own chunk: loaded when a task's panel first shows it. */
const Dependencies = lazyPanel(() => import("./Dependencies").then((m) => m.default), "the dependencies");
const ItemFields = lazyPanel(() => Promise.all([import("./ItemFields"), tokenTableSettled()]).then(([m]) => m.default), "the fields");
const ItemLinks = lazyPanel(() => import("./ItemLinks").then((m) => m.default), "the links");
const PullRequests = lazyPanel(() => import("./ItemLinks").then((m) => m.PullRequestsSection), "the pull requests");
const RelationsSection = lazyPanel(() => import("./Relations").then((m) => m.default), "the relations");
// A structured wait's questions and a structured answer render only on the tasks that have
// them, so their code and stylesheet load then, not with every task open.
const AnsweredQuestions = lazyPanel(() => import("./QuestionSummary").then((m) => m.AnsweredQuestions), "the answers");
const AskedQuestions = lazyPanel(() => import("./QuestionSummary").then((m) => m.AskedQuestions), "the questions");
const SubTasksSection = lazyPanel(() => import("./SubTasks").then((m) => m.default), "the sub-tasks");

// With its popover: the menu kit's chunk loads with it, not with the task. Pointing at or
// focusing the due button preloads it, so the picker opens at once.
const LazyDuePopover = lazyPanel(() => import("./DuePicker").then((m) => m.DuePopover), "the date picker");
const DUE_KEY = "Shift+d";
/** The inline title editor, loaded the first time Rename is used. */
const LazyTitleEditor = lazyPanel(() => Promise.all([import("./TitleEditor"), tokenTableSettled()]).then(([m]) => m.default), "the title editor");

function Title(p: { card: ItemCard; controller: ItemController; track: () => void; write: Write; frozen: () => boolean; directory: MentionDirectory | undefined; namer: MentionNamer }): JSX.Element {
  const store = p.controller.store;
  const frozen = p.frozen;
  const title = (): string => {
    p.track();
    return store.card?.title ?? p.card.title;
  };
  const mentions = () => {
    p.track();
    return store.titleMentions;
  };
  // The title and version an open edit started from; null when not editing.
  const [editing, setEditing] = createSignal<TitleBase | null>(null);
  const [notes, setNotes] = createSignal<string[]>([]);
  const start = (): void => {
    const from = p.controller.titleBase();
    if (from === null || frozen()) return;
    setNotes([]);
    setEditing(from);
  };
  return (
    <>
      <Show
        when={editing()}
        keyed
        fallback={
          <div class="item-title-row">
            {/* A click renames in place (as in Linear), unless it follows a link or selects text. */}
            <h2
              class="item-title"
              id="item-title"
              data-testid="item-title"
              data-editable={frozen() ? undefined : ""}
              onClick={(e) => {
                if (e.target instanceof Element && e.target.closest("a") !== null) return;
                if ((window.getSelection()?.toString() ?? "") !== "") return;
                start();
              }}
            >
              <MentionText text={title()} mentions={mentions()} namer={p.namer} />
            </h2>
            <Button variant="secondary" size="sm" testid="title-edit" disabled={frozen()} onClick={start}>
              Rename
            </Button>
          </div>
        }
      >
        {(base) => (
          <LazyTitleEditor
            controller={p.controller}
            write={p.write}
            frozen={frozen}
            directory={p.directory}
            base={base}
            onSaved={(saved) => {
              setEditing(null);
              setNotes(saved);
            }}
            onCancel={() => setEditing(null)}
          />
        )}
      </Show>
      <MentionNotes notes={notes()} />
    </>
  );
}

/** How the panel's notices name a refused picker write of each property. */
const PANEL_WHAT: Record<PropertyKind | "estimate" | "milestone", string> = {
  status: "change the status",
  priority: "set the priority",
  owner: "set the owner",
  labels: "change the labels",
  project: "set the project",
  milestone: "set the milestone",
  parent: "set the parent",
  estimate: "set the estimate",
};

const OwnerIcon = (): JSX.Element => navIcon("M10.5 5a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0ZM3 13v-1a5 5 0 0 1 10 0v1");
const EstimateIcon = (): JSX.Element => navIcon("M8 2 14 13H2ZM8 6v3m0 2v.25");
const LEVEL_LABEL: Record<SubscriptionLevel, string> = {
  all: "All activity",
  status: "Status changes",
  none: "Muted",
  unknown: "…",
};

const BellIcon = (): JSX.Element => navIcon("M4.25 11V7a3.75 3.75 0 0 1 7.5 0v4L13 12H3ZM7 14h2");
const CalendarIcon = (): JSX.Element => navIcon("M3 4h10v9H3zM3 7h10M5.5 2.5v3m5-3v3");
const TagIcon = (): JSX.Element => navIcon("M2.5 2.5h5l6 6-5 5-6-6ZM5 5h.1");
const ProjectIcon = (): JSX.Element => navIcon("m8 2 5.5 3v6L8 14l-5.5-3V5ZM2.5 5 8 8l5.5-3M8 8v6");
const PropertyValue = (p: { icon: () => JSX.Element; text: string }): JSX.Element => <>{p.icon()}<span title={p.text}>{p.text}</span></>;

function Fields(p: { move: (trigger: HTMLElement) => void; canMove: () => boolean; action: ItemActionRequest; queued: () => boolean; pickerReset: Accessor<number>; project: Accessor<Related | null | undefined>; projectFallback: () => string; parent: Accessor<Related | null | undefined>; card: ItemCard; props: ItemPanelProps; controller: ItemController; track: () => void; blocked: () => boolean; frozen: () => boolean; agentsById: Accessor<Map<string, Agent>>; addressBoard: () => string; write: Write; now: Accessor<number>; notify: (text: string) => void; report: (what: string, error: unknown) => void }): JSX.Element {
  const { props, controller, queued, track, blocked, frozen, agentsById, addressBoard, write, now, notify, report, project, projectFallback, parent, action, pickerReset, canMove, move } = p;
  const boardItem = p.card.id;
  const navigation = useContext(Navigation);
  const [busy, setBusy] = createSignal(false);
  const writeBlocked = (): boolean => blocked() || props.member() === false;
  const card = (): ItemCard => {
    track();
    return controller.store.card ?? p.card;
  };
  type WriteRow = PropertyKind | "estimate" | "milestone" | "due" | "subscribers";
  const disabled = (): boolean => busy() || queued() || frozen();
  const [failure, setFailure] = createSignal<{ row: WriteRow; text: string }>();
  const save = (row: WriteRow, what: string, send: (version: number) => Promise<unknown>): Promise<boolean> => {
    if (disabled()) return Promise.resolve(false);
    const { version } = card();
    setFailure(undefined);
    return write(what, setBusy, async () => send(version), (text) => {
      if (disposed && (row === "labels" || row === "project" || row === "milestone" || row === "parent")) navigation?.notify(`Could not ${what}.`);
      else setFailure({ row, text: redactText(text) });
    });
  };
  const RowError = (r: { row: WriteRow }): JSX.Element => (
    <Show when={failure()?.row === r.row}>
      <p class="muted" role="alert" data-testid="property-error">{failure()?.text}</p>
    </Show>
  );
  const labels = createMemo((): Label[] => {
    props.labelsTick();
    const found: Label[] = [];
    for (const id of card().labels ?? []) {
      const label = props.label(id);
      if (label) found.push(label);
    }
    return found;
  });
  const labelRows = capped(labels);
  const statusName = (): string => {
    return statusInfo()?.name ?? "…";
  };
  const agentOf = (id: string): AgentRef => agentsById().get(id) ?? { id, name: id };
  const nameOf = (id: string): string => agentLabel(agentOf(id));
  const [menu, setMenu] = createSignal<{ kind: RowKind; anchor: HTMLElement; back: HTMLElement; mod: MenuModule; subscriber?: string; project?: string } | null>(null);
  const subscribers = (): string[] => card().subscriber_ids ?? [];
  const subscriberRows = capped(() => [...subscribers()].sort((a, b) => Number(b === props.self) - Number(a === props.self)),
    () => menu()?.subscriber);
  const subscribed = (): boolean => props.self !== null && subscribers().includes(props.self);
  const owning = (): boolean => props.self !== null && card().owner?.id === props.self;

  /** The open "Reassign from @x?" question, answered through `resolve`. */
  const [steal, setSteal] = createSignal<(StealAsk & { to: string | null; resolve: (yes: boolean) => void }) | null>(null);
  const answerSteal = (yes: boolean): void => {
    const open = steal();
    setSteal(null);
    open?.resolve(yes && !writeBlocked());
  };
  let disposed = false;
  let releaseWait!: () => void;
  const gone = new Promise<void>((resolve) => (releaseWait = resolve));
  onCleanup(() => {
    disposed = true;
    const pending = failure();
    const current = controller.store.card;
    if (pending && current && movedRoute(current, props.boardId, props.number)) navigation?.notify(pending.text);
    releaseWait();
    answerSteal(false);
  });
  /**
   * Asks before taking the item to `to` (an agent id; null: no owner). The Owner field
   * shows the current owner meanwhile: the question names the new one.
   */
  const confirmSteal =
    (to: string | null) =>
    async (ask: StealAsk): Promise<boolean> => {
      if (disposed || writeBlocked()) return false;
      try {
        await Promise.race([loadStealConfirm(), gone]);
      } catch (error) {
        if (!disposed && !writeBlocked()) report(PANEL_WHAT.owner, error);
        return false;
      }
      if (disposed || writeBlocked()) return false;
      return new Promise((resolve) => setSteal({ ...ask, to: to === null ? null : nameOf(to), resolve }));
    };
  const scale = (): EstimateScale | undefined => props.estimateScale?.();
  const setEstimate = (points: number | null): void => {
    if (disabled()) return;
    const choices = scalePoints(scale());
    if (!choices.length || (points !== null && !choices.includes(points))) return;
    if ((card().estimate ?? null) === points) return closePicker();
    void save("estimate", PANEL_WHAT.estimate, (version) => controller.setEstimate(points, newIdempotencyKey(), version)).then((ok) => {
      if (ok) closePicker();
    });
  };
  const milestonesEnabled = (): boolean => props.features?.includes(PROJECT_MILESTONES_FEATURE) ?? false;
  const milestoneWritable = (): boolean => props.member() === true && props.membershipConfirmed === true && !props.membershipFailed && !blocked();
  const setMilestone = (id: MilestoneId | null, expectedProject?: string): void => {
    if (disabled() || !milestoneWritable()) return;
    const projectId = expectedProject ?? card().project_id;
    if (!projectId || card().project_id !== projectId) return closePicker();
    if ((card().milestone?.id ?? null) === id) return closePicker();
    void save("milestone", PANEL_WHAT.milestone, (version) => controller.setMilestone(id, projectId, newIdempotencyKey(), version)).then((ok) => {
      if (ok) closePicker();
    });
  };
  // The due date: a button that opens the picker (Linear's `Shift D` too).
  let dueButton: HTMLButtonElement | undefined;
  const [dueOpen, setDueOpen] = createSignal(false);
  const today = todaySignal();
  const dueNoun = (): string => (props.kind === "project" ? "Target date" : "Due date");
  const pickDue = (due: string | null): void => {
    if (disabled()) return;
    if ((card().due ?? null) === due) {
      setDueOpen(false);
      return;
    }
    void save("due", "set the date", (version) => controller.setDue(due, newIdempotencyKey(), version)).then((ok) => {
      if (ok) setDueOpen(false);
    });
  };
  onCleanup(
    registerShortcut({
      id: "item.due",
      key: DUE_KEY,
      scope: "panel",
      label: "Set due date",
      when: () => !!props.due && !disabled() && dueButton?.closest("[hidden]") === null,
      // From the row, so the picker gives the focus back to it (the popover returns it to its opener).
      run: () => {
        dueButton?.focus();
        setDueOpen(true);
      },
    }),
  );
  // Escape, an outside press or focus leaving the due row cancels a pending open.
  // Focus returns to the due-date button unless it moved to another control.
  createEffect(() => {
    if (!dueOpen()) return;
    onCleanup(dismissPending(dueButton, () => setDueOpen(false),
      (node) => dueButton?.parentElement?.contains(node) === true,
      () => document.querySelector('[data-testid="due-popover"]') === null));
  });
  const levels = (): boolean => props.subscriptionLevels === true;
  const levelOf = (id: string): SubscriptionLevel | undefined => {
    track();
    return controller.store.level(id);
  };
  const [joinLevel, setJoinLevel] = createSignal<SubscriptionLevel>("status");
  let subscribeButton: HTMLButtonElement | undefined;
  const removeSubscriber = (id: string): void => {
    const restore = afterRowRemoval(() => id === props.self && subscribers().length ? subscribeButton : buttons.subscriber);
    void save("subscribers", id === props.self ? "unsubscribe from this item" : "remove a subscriber", (version) => controller.removeSubscribers([id], version)).then((ok) => {
      if (ok && id === props.self) setJoinLevel("status");
      restore();
    });
  };
  const subscribe = (): void => {
    const self = props.self;
    if (self === null) return;
    void save("subscribers", "subscribe to this item", (version) => controller.addSubscribers([self], levels() ? joinLevel() : undefined, version))
      .then(() => restoreItemFocus(subscribeButton));
  };

  // The property pickers: the same menus as a card's, writing through this panel's paths.
  type MenuModule = Awaited<ReturnType<typeof loadPropertyMenu>>;
  let fields: HTMLElement | undefined;
  const aside = (): HTMLElement | undefined => fields?.closest("aside") ?? undefined;
  type PropertyRow = PropertyKind | "estimate" | "milestone" | "subscriber";
  type RowKind = PropertyRow | "subscription-level";
  const menuBlocked = (kind: RowKind): boolean => disabled()
    || (kind === "estimate" && !estimatesOn(scale()))
    || (kind === "milestone" && (!milestonesEnabled() || !card().project_id || !milestoneWritable()));
  const buttons: Partial<Record<RowKind, HTMLElement>> = {};
  let opening = 0;
  const closePicker = (): void => {
    const back = menu()?.back;
    setMenu(null);
    restoreItemFocus(back);
  };
  const closePickers = (): void => {
    opening += 1;
    setMenu(null);
    setDueOpen(false);
  };
  createEffect(on(pickerReset, closePickers, { defer: true }));
  const openMenu = (kind: RowKind, from?: HTMLElement, subscriber?: string): void => {
    const anchor = from ?? buttons[kind];
    if (!anchor || menuBlocked(kind)) return;
    const active = document.activeElement;
    const back = active instanceof HTMLElement && aside()?.contains(active) ? active : anchor;
    const openProject = kind === "milestone" ? card().project_id : undefined;
    const ticket = (opening += 1);
    setMenu(null);
    const stop = dismissPending(back, () => {
      if (ticket === opening) opening += 1;
    });
    void loadPropertyMenu().then(
      (mod) => {
        stop();
        const at = document.activeElement;
        const stayed = at === active || at === null || at === document.body;
        if (ticket === opening && stayed && anchor.isConnected && !menuBlocked(kind) && (kind !== "milestone" || card().project_id === openProject)) {
          setMenu({ kind, anchor, back, mod, subscriber, project: openProject });
        }
      },
      () => {
        stop();
        if (ticket === opening) notify("Could not load the menu. Try again.");
      },
    );
  };
  onCleanup(() => {
    opening += 1;
  });
  const update = (params: Omit<UpdateItemParams, "item">, version: number): Promise<ItemCard> =>
    controller.updateProperties({ ...params, if_version: version }, newIdempotencyKey(), boardItem);
  const assignMe = (self: string): void => {
    if (card().owner?.id !== self) void save("owner", PANEL_WHAT.owner, (version) => target.write.owner(self, version));
  };
  const target: PropertyTarget = {
    get id() {
      return card().id;
    },
    get kind() {
      return card().kind;
    },
    card,
    ref: () => `${props.slug()}#${card().number}`,
    statuses: () => {
      track();
      return controller.statuses();
    },
    labels: () => {
      props.labelsTick();
      return props.labelCatalog?.() ?? [];
    },
    boardId: props.boardId,
    slugOf: (board) => (board === props.boardId ? props.slug() : props.boardSlug?.(board)),
    rpc: props.rpc,
    self: props.self,
    unavailable: writeBlocked,
    notify: (text) => notify(redactText(text)),
    report: (error, prop) => report(PANEL_WHAT[prop], error),
    write: {
      status: (status, version) => controller.setStatus(status, newIdempotencyKey(), version),
      priority: (level, version) => controller.setPriority(level, newIdempotencyKey(), version),
      owner: (id, version) => controller.setOwner(id, props.ownerGuard ? confirmSteal(id) : undefined, version).then(() => undefined),
      labels: (change, version) => update({ ...(change.add.length ? { add_labels: change.add } : {}), ...(change.remove.length ? { remove_labels: change.remove } : {}), ...(change.createMissing ? { create_missing: true } : {}) }, version),
      project: (ref, version) => update({ project: ref }, version),
      parent: (ref, version) => update({ parent: ref }, version),
    },
  };
  const overlayBlocked = (): boolean => {
    const open = menu();
    return writeBlocked()
      || (open?.kind === "estimate" && !estimatesOn(scale()))
      || (open?.kind === "milestone" && (!milestonesEnabled() || !card().project_id || card().project_id !== open.project || !milestoneWritable()))
      || (open?.kind === "subscription-level" && (open.subscriber === undefined ? props.self === null || subscribed() || owning() : !subscribers().includes(open.subscriber)));
  };
  keepFocusOnChange(overlayBlocked, (element) => {
    const kind = menu()?.kind;
    return (kind !== undefined && layerContains(`[data-testid="${kind}-menu"]`, element))
      || (steal() !== null && element.closest('[data-testid="steal-confirm"]') !== null)
      || (dueOpen() && element.closest('[data-testid="due-popover"]') !== null);
  }, () => blocked() ? undefined : aside());
  createEffect(on(overlayBlocked, (isBlocked) => {
    if (isBlocked) closePickers();
  }));
  createEffect(() => {
    const ask = steal();
    if (!ask) return;
    const lost = writeBlocked();
    if (!lost && card().owner?.id === ask.from.id) return;
    notify(lost ? "You can no longer change the owner." : "The owner changed while you were deciding.");
    answerSteal(false);
  });
  // A focused read-only panel still owns its shortcuts.
  onCleanup(setPanelSurface({
    open: openMenu,
    assignMe: () => {
      if (props.self !== null) assignMe(props.self);
    },
    contains: (node) => aside()?.contains(node) === true,
    blocked: disabled,
  }));
  const statusInfo = (): { name: string; category: StatusCategory; color?: string } | undefined => {
    track();
    return controller.status(card().status_id);
  };
  onItemAction(action, "parent", frozen, (trigger) => openMenu("parent", trigger));
  const ownerNoun = (): string => card().kind === "project" ? "Lead" : "Owner";
  const ownerName = (): string | undefined => {
    const owner = card().owner;
    return owner && agentLabel(agentsById().get(owner.id) ?? owner);
  };
  const ownerText = createMemo(() => redactText(agentsById().get(card().owner?.id ?? "")?.display_name || ownerName() || `${writeBlocked() ? "No" : "Set"} ${ownerNoun().toLowerCase()}`));
  const dueText = (): string => dueLabel(card().due ?? "", today()) || (writeBlocked() ? "No date" : `Set ${dueNoun().toLowerCase()}`);
  const dueAria = (): string => `${dueNoun()}: ${dueText()}`;
  const dueState = () => dueMark(card().due, today(), card().completed_at !== undefined || card().status_category === "done");
  const priorityText = (): string => card().priority === "unknown" ? "Unknown" : priorityName(card().priority);
  const estimateText = (): string => {
    const points = card().estimate;
    if (points === undefined) return writeBlocked() ? "No estimate" : "Set estimate";
    if (!scalePoints(scale()).includes(points)) return `${points} (off the scale)`;
    return scale() === "tshirt" ? estimateLabel(scale(), points) : `${points} ${points === 1 ? "point" : "points"}`;
  };
  const boardName = (): string => redactText(props.board()?.name ?? "");
  const boardRow = (): JSX.Element => <PropertyValue icon={() => boardMark(props.board())} text={boardName()} />;
  const dueRow = (): JSX.Element => <PropertyValue icon={CalendarIcon} text={dueText()} />;
  const subscriberUnavailable = () => props.agents() === undefined;
  const PropButton = (b: { kind: PropertyRow; label: string; testid: string; unset?: boolean; disabled?: boolean; readOnly?: boolean; children: JSX.Element }): JSX.Element => (
    <>
      <Show when={!writeBlocked() && !b.readOnly} fallback={
        <Show when={b.kind !== "labels" && b.kind !== "project"}>
          <span class="prop-row" data-unset={b.unset || undefined} data-testid={b.testid} aria-label={b.label}>{b.children}</span>
        </Show>
      }>
        {(() => {
          const button = (
            <button type="button" class="prop-row prop-btn" data-unset={b.unset || undefined}
              ref={(el) => (buttons[b.kind] = el)} data-testid={b.testid} aria-haspopup="menu"
              aria-expanded={menu()?.kind === b.kind} aria-label={b.label}
              disabled={disabled() || b.disabled} onClick={() => openMenu(b.kind)}>
              {b.children}
            </button>
          );
          return b.kind === "subscriber" ? <Tooltip label={b.label}>{button}</Tooltip> : button;
        })()}
      </Show>
      <Show when={b.kind === "status" || b.kind === "owner" || b.kind === "priority" || b.kind === "estimate"}>
        <RowError row={b.kind as WriteRow} />
      </Show>
    </>
  );

  const LevelButton = (b: { id?: string; label: string }): JSX.Element => (
    <IconButton class="row-action" size="sm" icon={b.id ? BellIcon : ChevronDownIcon} label={b.label} aria-haspopup="menu"
      aria-expanded={menu()?.kind === "subscription-level" && menu()?.subscriber === b.id}
      testid={b.id && b.id !== props.self ? "subscriber-level" : "subscribe-level"}
      disabled={disabled()} onClick={(e) => openMenu("subscription-level", e.currentTarget as HTMLElement, b.id)} />
  );

  return (
    <>
      <section class="item-properties item-section" ref={fields} data-testid="item-fields" data-version={card().version}>
        <h3>Properties <Show when={queued()}><span class="muted" role="status">Saving…</span></Show></h3>
        <PropButton kind="status" label={redactText(`Status: ${statusName()}. Change status`)} testid="status-edit">
          <StatusGlyph category={statusInfo()?.category ?? "unknown"} color={statusInfo()?.color} />
          <span data-testid="item-status">{redactText(statusName())}</span>
        </PropButton>
        <Show when={card().kind === "task"} fallback={
          <a class="prop-row prop-btn" data-testid="item-board" href={boardHash(addressBoard(), "project")}>
            {boardRow()}
          </a>
        }>
          <Show when={canMove()} fallback={<span class="prop-row" data-testid="item-board">{boardRow()}</span>}>
            <button type="button" class="prop-row prop-btn" data-testid="item-board" aria-haspopup="dialog"
              aria-label={`${boardName()}. Move to board`} disabled={disabled()} onClick={(e) => move(e.currentTarget)}>
              {boardRow()}
            </button>
          </Show>
        </Show>
        <PropButton kind="owner" label={`${ownerNoun()}: ${ownerName() ?? "Unassigned"}`}
          testid="owner-picker" unset={card().owner === undefined}>
          <Show when={card().owner} fallback={<OwnerIcon />}>
            {(owner) => <PresenceDot ui={props.presence ?? null} agent={owner()} />}
          </Show>
          <span title={ownerText()}>{ownerText()}</span>
          <Show when={card().owner ? card().owner_active_at : undefined}>
            {(at) => (
              <span class="owner-active" data-testid="item-owner-active" data-active-at={at()} title={absoluteTime(at())}>
                {activeAgo(at(), now())}
              </span>
            )}
          </Show>
        </PropButton>
        <PropButton kind="priority" label={`Priority: ${priorityText()}`} testid="item-priority" unset={card().priority === "none"}>
          <PriorityIcon priority={card().priority} />
          <span>{card().priority === "none" && !writeBlocked() ? "Set priority" : priorityText()}</span>
        </PropButton>
        <Show when={estimatesOn(scale())}>
          <PropButton kind="estimate" label={`Estimate: ${estimateText()}`} testid="item-estimate" unset={card().estimate === undefined}>
            <PropertyValue icon={EstimateIcon} text={estimateText()} />
          </PropButton>
        </Show>
        <Show when={props.due}>
          <div class="due-property">
            <Show when={!writeBlocked()} fallback={<span class="prop-row due-button" data-testid="item-due" data-mark={dueState()} aria-label={dueAria()}>{dueRow()}</span>}>
              <button ref={dueButton} type="button" class="prop-row prop-btn due-button"
                onPointerEnter={LazyDuePopover.preload} onFocus={LazyDuePopover.preload}
                data-testid="item-due" data-unset={card().due === undefined || undefined}
                data-mark={dueState()}
                aria-haspopup="dialog" aria-expanded={dueOpen()} aria-label={dueAria()} aria-keyshortcuts={DUE_KEY}
                disabled={disabled()} onClick={() => setDueOpen(!dueOpen())}>
                {dueRow()}
              </button>
              <Show when={dueOpen()}>
                <LazyDuePopover anchor={() => dueButton} onClose={() => setDueOpen(false)} value={card().due} today={today()} noun={dueNoun()} onPick={pickDue} waiting={disabled()} notice={failure()?.row === "due" ? failure()?.text : undefined} />
              </Show>
            </Show>
            <RowError row="due" />
          </div>
        </Show>
      </section>
      <section class="item-section">
        <h3>Labels <Show when={labels().length > 0}><span class="muted">{labels().length}</span></Show></h3>
        <div class="labels property-labels" data-testid="item-labels">
          <For each={labelRows.shown()}>{(label) => <span class="column-label" tabindex="-1" onPointerOver={(e) => {
            const text = e.currentTarget.querySelector<HTMLElement>(".label-text");
            if (text) text.title = text.scrollWidth > text.clientWidth ? redactText(label.name) : "";
          }}><LabelChip label={label} /></span>}</For>
          <PropButton kind="labels" label={labels().length ? "Change labels" : "Add a label"} testid="labels-edit" unset={!labels().length}>
            <Show when={labels().length} fallback={<><TagIcon /><span>Add label</span></>}><PlusIcon /></Show>
          </PropButton>
          <Show when={writeBlocked() && !labels().length}><span class="prop-row" data-unset="">No labels</span></Show>
        </div>
        {labelRows.more()}
        <RowError row="labels" />
      </section>
      <Show when={card().kind === "task"}>
        <section class="item-section">
          <h3>Project</h3>
          <div class="project-property">
            <PropButton kind="project" label={card().project_id ? "Change project" : "Set project"} testid="project-edit" unset={!card().project_id}>
              <PropertyValue icon={ProjectIcon} text={redactText(project()?.title ?? (card().project_id ? projectFallback() : "Set project"))} />
            </PropButton>
            <Show when={card().project_id ? project() : null} fallback={
              <Show when={writeBlocked()}><span class="prop-row"><PropertyValue icon={ProjectIcon} text={projectFallback()} /></span></Show>
            }>
              {(item) => {
                const title = () => redactText(item().title);
                return <a class="prop-row prop-btn project-open" href={itemHash(addressBoard(), "project", item().number)}
                  data-testid="item-project" aria-label={`Open project: ${title()}`} title={title()}>
                  <Show when={!writeBlocked()} fallback={<><ProjectIcon /><span>{title()}</span></>}>
                    <ChevronRightIcon />
                  </Show>
                </a>;
              }}
            </Show>
          </div>
          <RowError row="project" />
        </section>
        <Show when={milestonesEnabled() && card().project_id}>
          <section class="item-section" data-testid="milestone-section">
            <h3>Milestone</h3>
            <PropButton
              kind="milestone"
              label={card().milestone ? redactText(`Milestone: ${card().milestone!.name}. Change milestone`) : "Milestone: No milestone. Set milestone"}
              testid="milestone-edit"
              unset={!card().milestone}
              readOnly={!milestoneWritable()}
            >
              <PropertyValue
                icon={() => MilestoneIcon(card().milestone !== undefined)}
                text={card().milestone ? redactText(card().milestone!.name) : (milestoneWritable() ? "Set milestone" : "No milestone")}
              />
            </PropButton>
          </section>
        </Show>
        <RowError row="milestone" />
        <Show when={card().parent_id}>
          <section class="item-section"><h3>Parent</h3>
            <div class="column-row">
              <Show when={parent()} fallback={<span class="muted">{parent() === null ? "Parent unavailable" : "…"}</span>}>
                {(item) => <TaskReference href={itemHash(addressBoard(), "task", item().number)}
                  reference={`${props.slug()}#${item().number}`} title={item().title}
                  category={(track(), controller.status(item().status_id)?.category ?? item().status_category)}
                  status={(track(), controller.statusName(item().status_id))} testid="item-parent" />}
              </Show>
            </div>
          </section>
        </Show>
        <RowError row="parent" />
      </Show>
      <section class="item-section">
        <SectionHeading>Subscribers</SectionHeading>
        <ul class="column-list subscribers" data-testid="item-subscribers" data-count={card().subscriber_count}>
          <For each={subscriberRows.shown()}>
            {(id) => {
              const personal = id === props.self;
              const name = () => nameOf(id);
              const selfLabel = () => personal ? name() + " (you)" : name();
              const levelLabel = () => personal ? "Your subscription level" : "Subscription level of " + name();
              return (
                <li class="column-row" data-testid="subscriber-chip" data-agent={id} data-self={personal || undefined} data-level={levels() ? levelOf(id) ?? "" : undefined}>
                  <PresenceDot ui={props.presence ?? null} agent={agentOf(id)} />
                  <span class="column-text" title={selfLabel()}>{selfLabel()}</span>
                  <Show when={!writeBlocked()} fallback={<Show when={levels()}><span class="muted">{LEVEL_LABEL[levelOf(id) ?? "unknown"]}</span></Show>}>
                    <Show when={levels()}>
                      <LevelButton id={id} label={levelLabel()} />
                    </Show>
                    <Show when={personal} fallback={
                      <SectionRemove label={"Remove subscriber " + name()}
                        disabled={disabled()} onClick={() => removeSubscriber(id)} />
                    }>
                      <Button ref={(el) => (subscribeButton = el)} variant="ghost" class="row-action" size="sm" testid="subscribe-toggle"
                        disabled={disabled()} onClick={() => removeSubscriber(id)}>Unsubscribe</Button>
                    </Show>
                  </Show>
                </li>
              );
            }}
          </For>
        </ul>
        {subscriberRows.more()}
        <Show when={!writeBlocked()} fallback={<Show when={!subscribers().length}><span class="prop-row" data-unset="">No subscribers</span></Show>}>
          <div class="subscriber-controls">
            <Show when={props.self !== null && !subscribed() && !owning()}>
              <div class="column-row">
                <button type="button" ref={(el) => (subscribeButton = el)} class="prop-row prop-btn" data-unset="" data-testid="subscribe-toggle"
                  disabled={disabled()} onClick={subscribe}><BellIcon /><span>Subscribe</span></button>
                <Show when={levels()}><LevelButton label="Subscribe at" /></Show>
              </div>
            </Show>
            <PropButton kind="subscriber" label="Add subscriber" testid="subscriber-picker" disabled={subscriberUnavailable()} unset={!subscribers().length}>
              <PlusIcon /><Show when={!subscribers().length}><span>Add subscriber</span></Show>
            </PropButton>
            <Show when={owning()}><span class="muted">You own this.</span></Show>
          </div>
        </Show>
        <RowError row="subscribers" />
      </section>
      <Show when={menu()} keyed>
        {(was) => {
          const Menu = was.mod.PanelMenu;
          return (
            <Menu
              open={was}
              target={target}
              controller={controller}
              levelLabels={LEVEL_LABEL}
              level={() => was.subscriber === undefined ? joinLevel() : levelOf(was.subscriber)}
              levels={levels}
              joinLevel={setJoinLevel}
              closed={(restore) => restore ? closePicker() : setMenu(null)}
              waiting={disabled}
              notice={failure()?.row === was.kind ? failure()?.text : undefined}
              save={save}
              what={PANEL_WHAT}
              agents={props.agents}
              titleSearch={props.titleSearch === true}
              estimateScale={scale}
              setEstimate={setEstimate}
              setMilestone={setMilestone}
              tap={props.tap}
              onReload={props.onReload}
              presence={props.presence ?? null}
            />
          );
        }}
      </Show>
      <Show when={steal()}>
        {(ask) => (
          // ConfirmDialog renders on the body, above the panel (its own stacking context).
          <StealConfirm ask={ask()} answer={answerSteal} waiting={frozen()} />
        )}
      </Show>
    </>
  );
}

/** The description editor, loaded the first time Edit is used. */
const LazyDescriptionEditor = lazyPanel(() => Promise.all([import("./DescriptionEditor"), tokenTableSettled()]).then(([m]) => m.default), "the description editor");

function Description(p: { controller: ItemController; track: () => void; write: Write; frozen: () => boolean; setNotice: (text: string | null) => void; directory: MentionDirectory | undefined; namer: MentionNamer; refs?: TaskRefScope }): JSX.Element {
  const store = p.controller.store;
  const frozen = p.frozen;
  // The text, version and timeline an open edit started from; null when not editing.
  const [editing, setEditing] = createSignal<EditBase | null>(null);
  const text = (): string => {
    p.track();
    return store.description;
  };
  const mentions = () => {
    p.track();
    return store.descriptionMentions;
  };
  const [notes, setNotes] = createSignal<string[]>([]);
  const [opening, setOpening] = createSignal(false);
  const stale = (): boolean => {
    p.track();
    return store.textStale;
  };
  // The editor starts from the held text and that text's own version, never
  // the card's (which may be newer): a stale text is re-pulled first.
  const start = (): void => {
    if (opening() || frozen()) return;
    setOpening(true);
    p.controller.beginEdit().then((from) => {
      setOpening(false);
      if (from === null) {
        p.setNotice("The description changed and could not be loaded; try again.");
        return;
      }
      setNotes([]);
      setEditing(from);
    });
  };
  return (
    <section class="item-section" aria-labelledby="item-description-head" data-testid="description-section" data-stale={stale() ? "true" : "false"}>
      <div class="section-head">
        <h3 id="item-description-head">Description</h3>
        <Show when={stale()}>
          <span class="muted" data-testid="description-updating">updating…</span>
        </Show>
        <span class="spacer" />
        <Show when={editing() === null}>
          <Button variant="secondary" size="sm" testid="description-edit" disabled={opening() || frozen()} onClick={start}>
            {opening() ? "Loading…" : "Edit"}
          </Button>
        </Show>
      </div>
      <Show
        when={editing()}
        keyed
        fallback={
          <Show when={text().trim() !== ""} fallback={<p class="muted" data-testid="description-empty">No description.</p>}>
            <Markdown text={text()} class="item-description" testid="item-description" mentions={mentions()} namer={p.namer} refs={p.refs} />
          </Show>
        }
      >
        {(base) => (
          <LazyDescriptionEditor
            controller={p.controller}
            write={p.write}
            frozen={frozen}
            directory={p.directory}
            base={base}
            onSaved={(saved) => {
              setEditing(null);
              setNotes(saved);
            }}
            onCancel={() => setEditing(null)}
          />
        )}
      </Show>
      <MentionNotes notes={notes()} />
    </section>
  );
}

/**
 * The activity feed: the item's history with its comments interleaved by
 * time (`mergeFeed`), each entry with its values (status, label, agent and
 * PR chips, "renamed from X to Y", "description edited" with its diff on
 * demand), and the comment form at the bottom. Both lists read newest first
 * and render oldest to newest; "Load older" sits above the feed.
 */
function Activity(p: { controller: ItemController; track: () => void; blocked: () => boolean; write: Write; now: Accessor<number>; props: ItemPanelProps; directory: MentionDirectory | undefined; namer: MentionNamer; refs?: TaskRefScope; agent: (id: string) => Agent | undefined; attach?: AttachmentsEnv }): JSX.Element {
  const store = p.controller.store;
  /** A reload's read is in flight: nothing may start a page or a write. */
  const frozen = (): boolean => {
    p.track();
    return p.blocked() || p.controller.reloading;
  };
  const [body, setBody] = createSignal("");
  let form: HTMLFormElement | undefined;
  /** Who the item waits on: their chips are flagged. */
  const waitingOn = (): string[] => {
    p.track();
    return recipientIds(store.card);
  };
  const [busy, setBusy] = createSignal(false);
  const [notes, setNotes] = createSignal<string[]>([]);
  /** Files chosen for the next comment: uploaded with `X-Board-Comment` once it posts. */
  const [files, setFiles] = createSignal<File[]>([]);
  // An unposted comment asks before a move or a session switch drops it (`navGuard.ts`).
  onCleanup(registerDraft("a comment", () => body().trim() !== "" || files().length > 0));
  const [openRevision, setOpenRevision] = createSignal<number | null>(null);
  const cache: FeedCache = new Map();
  /** A structured wait's questions as asked, from its history entry when loaded: the answer rows' headers. */
  const askedFor = (waitId: string): WaitQuestion[] | undefined => {
    for (const entry of entries()) {
      if (entry.event === undefined) continue;
      for (const change of readChanges(entry.event.data) ?? []) if (change.field === "waiting_on" && change.to?.wait_id === waitId && change.to.questions) return change.to.questions;
    }
    return undefined;
  };
  const entries = (): FeedEntry[] => {
    p.track();
    return mergeFeed(store.history.items, store.comments.items, historyProgress(store.history), cache);
  };
  /**
   * Comment threads (manifest feature `comment.threads`): each root is a
   * card with its replies, so a reply is never an entry of its own (one
   * whose root is not in the feed yet waits for it). Without the feature,
   * the comments stay flat, with no reply or resolve controls.
   */
  const threaded = (): boolean => p.props.features?.includes(THREADS_FEATURE) === true;
  /**
   * One row object per root, kept by id: a root's entry is rebuilt when its
   * comment first comes from the list and then from its event, and a new
   * object would remount its card (focus and a composer's caret lost). A
   * comment's body never changes; its thread's state comes from the store.
   */
  const rootRows = new Map<string, FeedEntry>();
  /** Each comment's seq as the feed holds it now (its event's, once it arrived), for a kept row's `data-seq`. */
  const commentSeqs = createMemo(() => {
    const seqs = new Map<string, number | undefined>();
    for (const entry of entries()) if (entry.type === "comment") seqs.set(entry.comment.id, entry.event?.seq);
    return seqs;
  });
  const shownEntries = (): FeedEntry[] => {
    const all = entries();
    if (!threaded()) return all;
    const rows: FeedEntry[] = [];
    const roots = new Set<string>();
    for (const entry of all) if (entry.type === "comment" && replyRoot(entry.comment, entry.event) === undefined) roots.add(entry.comment.id);
    for (const entry of all) {
      if (entry.type !== "comment") rows.push(entry);
      // A reply whose root is not loaded yet (an older page) stays a row of its own, marked as a reply.
      // Never cached in `rootRows`: a deleted reply must show its current (redacted) text.
      else if (replyRoot(entry.comment, entry.event) !== undefined && !roots.has(replyRoot(entry.comment, entry.event) as string)) rows.push(entry);
      else if (replyRoot(entry.comment, entry.event) === undefined) {
        let held = rootRows.get(entry.comment.id);
        if (held === undefined) {
          held = entry;
          rootRows.set(entry.comment.id, held);
        }
        rows.push(held);
      }
    }
    return rows;
  };
  /** A comment's body and files, as the feed shows them (a root, a reply, a flat comment). */
  const commentBody = (comment: Comment): JSX.Element => (
    <>
      {/* A structured answer reads compactly (each question → the chosen labels); its text on demand. */}
      <Show when={comment.structured} fallback={<Markdown text={comment.body} class="comment-body" testid="comment-body" mentions={comment.mentions} namer={p.namer} refs={p.refs} />}>
        {(structured) => <AnsweredQuestions structured={structured()} questions={askedFor(structured().wait_id)} body={comment.body} mentions={comment.mentions} namer={p.namer} />}
      </Show>
      <Show when={p.attach}>{(env) => <AttachmentChips env={env()} comment={comment.id} />}</Show>
    </>
  );
  /**
   * Each thread's view state (draft, files, key, open composer, expanded), kept for the page's life
   * by account, store, item and root (`keptThreadUi`): a task switch or a close keeps its draft.
   */
  const threadUis = new Map<string, ThreadUi>();
  onCleanup(() => releaseThreadUis(threadUis));
  const uiOf = (root: string): ThreadUi => {
    const key = `${p.props.self ?? ""}\n${store.storeId ?? ""}\n${store.id ?? ""}\n${root}`;
    let held = threadUis.get(key);
    if (held === undefined) {
      held = keptThreadUi(key);
      threadUis.set(key, held);
    }
    return held;
  };
  // The top-level composer keeps its upload queue even if no thread rows render.
  const commentUploads = (): ThreadUi => uiOf("");
  const me = (): AgentRef => {
    const id = p.props.self ?? "";
    return { id, name: p.props.agents()?.find((agent) => agent.id === id)?.name ?? "you" };
  };
  const threadEnv: ThreadEnv = {
    controller: p.controller,
    track: p.track,
    write: p.write,
    now: p.now,
    frozen: () => frozen() || p.props.member() === false,
    mayWrite: () => p.props.member() !== false,
    presence: p.props.presence ?? null,
    directory: p.directory,
    waitingOn,
    attach: p.attach,
    self: me,
    ui: uiOf,
    body: commentBody,
    namer: p.namer,
    agent: p.agent,
  };
  createEffect(() => {
    if (threadEnv.frozen() || store.id === null) return;
    commentUploads();
    resumeReplies(threadEnv, threadUis.values());
  });
  let section: HTMLElement | undefined;
  /** The thread of the comment (or control) with focus in this feed, if any. */
  const focusedRoot = (): string | undefined => {
    const active = document.activeElement;
    if (!(active instanceof Element) || section === undefined || !section.contains(active)) return undefined;
    return active.closest("[data-thread-root]")?.getAttribute("data-thread-root") ?? undefined;
  };
  // `R` (Linear's key) replies to the focused comment: its thread's composer takes focus, and the
  // reply goes to the root. The registry keeps single keys out of fields, dialogs and menus.
  createEffect(() => {
    if (!threaded()) return;
    const off = registerShortcut({
      id: "comment.reply",
      key: REPLY_KEY,
      scope: "panel",
      label: "Reply to comment",
      when: () => threadEnv.mayWrite() && focusedRoot() !== undefined,
      run: () => {
        const root = focusedRoot();
        if (root === undefined) return;
        const ui = uiOf(root);
        ui.setOpened(true);
        if (ui.composing()) {
          section?.querySelector<HTMLElement>(`[data-thread-root="${CSS.escape(root)}"] [data-testid="thread-reply-text"]`)?.focus();
          return;
        }
        // A light row loads the thread's card first; the composer takes the focus once it renders.
        openComposer(ui);
      },
    });
    onCleanup(off);
  });
  // Runs of events between comments collapse into summary rows (`store/feedGroups.ts`).
  // With threads, only roots split a run: a reply shows inside its root's card.
  const groups = new Map<string, Group>();
  // A row the viewer is using stays a row (`groupFeed`'s `pinned`): a row shown on its own with its
  // revision diff open keeps its place, and the diff its state, when a later event would fold it.
  let shownAlone = new Set<string>();
  /** The row that was first when the last older page was asked for (`pageWithFocus`). */
  let anchorKey: string | undefined;
  /** The entries whose revision diff is open (one revision at most). */
  const usingRevision = (): Set<string> => {
    const revision = openRevision();
    const using = new Set<string>();
    if (revision === null) return using;
    for (const entry of entries()) {
      if (entry.type === "event" && (readChanges(entry.event.data) ?? []).some((change) => change.field === "description" && change.revision === revision)) using.add(entry.key);
    }
    return using;
  };
  const rows = stableRows(
    (): FeedRow[] => {
      // Also the row that was first before an older page came: a new edit above it must not fold it away.
      const pinned = new Set([...usingRevision(), ...(anchorKey === undefined ? [] : [anchorKey])].filter((key) => shownAlone.has(key)));
      const list = groupFeed(shownEntries(), groups, pinned);
      shownAlone = new Set(list.flatMap((row) => (row.type === "group" ? [] : [row.key])));
      return list;
    },
    usingRevision,
  );
  const count = (): number => {
    p.track();
    return store.commentCount;
  };
  const loaded = (): boolean => {
    p.track();
    return store.history.loaded && store.comments.loaded;
  };
  const more = (): boolean => {
    p.track();
    // Either list has an older page: history and comments page on their own cursors and sizes.
    return (store.history.loaded && !store.history.complete) || (store.comments.loaded && !store.comments.complete);
  };
  const paging = (): boolean => {
    p.track();
    return p.controller.historyLoading;
  };
  const historyFailed = (): boolean => {
    p.track();
    return p.controller.historyFailed !== null;
  };
  const commentsPaging = (): boolean => {
    p.track();
    return p.controller.commentsLoading;
  };
  const commentsFailed = (): boolean => {
    p.track();
    return p.controller.commentsFailed !== null;
  };
  const describeContext = {
    status: (id: string) => {
      p.track();
      return p.controller.status(id);
    },
  };
  const parts: PartContext = {
    slug: p.props.slug,
    addressBoard: p.props.addressBoard,
    boardId: () => p.props.boardId,
    boardSlug: (board) => p.props.boardSlug?.(board),
    revision: (revision) => setOpenRevision(openRevision() === revision ? null : revision),
    openRevision,
  };
  /** The comment draft's idempotency keys (`DraftKey`). */
  const commentKeys = new DraftKey();
  const post = (e: SubmitEvent): void => {
    e.preventDefault();
    const text = body();
    // A reload's read is in flight (`frozen`): nothing may start a write, Ctrl/Cmd+Enter included
    // (`requestSubmit` ignores the disabled Post button).
    if (text.trim() === "" || busy() || frozen() || !threadEnv.mayWrite() || commentBytes(text) > MAX_COMMENT_BYTES) return;
    const chosen = p.attach === undefined ? [] : files();
    const uploads = chosen.length === 0 ? undefined : commentUploads();
    const keepFiles = uploads && trackFiles(uploads);
    let written: Awaited<ReturnType<ItemController["addComment"]>> | undefined;
    setNotes([]);
    // One idempotency key per draft: a retry of the same text after a lost answer replays the first
    // comment instead of posting it twice (as the quick reply does).
    const key = commentKeys.for(text);
    void p
      .write("add the comment", (value) => {
        setBusy(value);
        uploads?.setSending(value);
        if (!value) keepFiles?.(true);
      }, async () => {
        // Comments only: the wire's `kind` stays for older clients, always `comment` from here.
        const result = await p.controller.addComment(text, "comment", key);
        commentKeys.settle();
        written = result;
        setBody("");
        setFiles([]);
        if (!uploads || !keepFiles?.()) return;
        uploads.owed.push({ reply: result.comment.id, board: p.props.boardId, files: chosen.map((file) => ({ file, key: newIdempotencyKey() })) });
        await sendOwedFiles(threadEnv, uploads);
      })
      .then((ok) => {
        // The notes' code loads only when there is something to say.
        // Also for any `@` in the text: the check after posting compares what the editor showed
        // as mentions with what the server mentioned (`missedMentions`).
        if (!ok || !written || !(hasOutcomeNotes(written) || text.includes("@"))) return;
        const outcome = written;
        import("../mentionNotes").then(
          // The check after posting only where the daemon parses mentions (the `@` list is on).
          (m) => setNotes([...m.outcomeNotes(outcome), ...(p.directory !== undefined ? m.missedMentions(text, outcome) : [])]),
          () => setNotes(["The comment posted. The mention results could not be shown. If the board was updated, reload the page."]),
        );
      });
  };
  const purge = (run: () => Promise<void>, setPurging: (value: boolean) => void): Promise<boolean> => p.write("purge the description revisions", setPurging, run);
  /**
   * Restores a revision's text (Linear's "restore this version"): a new
   * revision with that text, written with `if_version` from the text held
   * now, so a newer edit from elsewhere is refused, never overwritten.
   */
  const restore = (text: string, setRestoring: (value: boolean) => void): Promise<boolean> =>
    p.write("restore this version", setRestoring, async () => {
      const base = await p.controller.beginEdit();
      if (base === null) throw new Error("the description is still loading; try again");
      if (base.text === text) return;
      const result = await p.controller.saveDescription(text, base);
      if (!result.ok) throw result.conflict ? new Error("the description changed meanwhile; review the newer text first") : result.error;
    });
  /** Restoring is a description edit: anyone who may edit (not a known non-member). */
  const restoreAllowed = (): boolean => p.props.member() !== false;
  /** Purging is a board write and also follows the daemon's role checks. */
  const purgeAllowed = (): boolean => {
    p.track();
    const member = p.props.member();
    return member !== false && canPurgeRevisions(p.props.self, store.card?.owner?.id, member, p.props.admin?.() ?? null);
  };
  const eventRow = (event: EventEnvelope): JSX.Element => (
    <HistoryEntry event={event} context={describeContext} parts={parts} now={p.now} controller={p.controller} openRevision={openRevision} close={() => setOpenRevision(null)} purge={purge} canPurge={purgeAllowed()} restore={restoreAllowed() ? restore : undefined} current={() => {
      p.track();
      return store.description;
    }} frozen={frozen} viewKind={p.props.kind} agent={p.agent} presence={p.props.presence ?? null} />
  );
  const [loadingOlder, setLoadingOlder] = createSignal(false);
  let headEl: HTMLHeadingElement | undefined;
  let listEl: HTMLOListElement | undefined;
  let moreBtn: HTMLButtonElement | undefined;
  const pageWithFocus = async (run: () => Promise<void>, trigger: HTMLButtonElement | undefined, onError: () => string | undefined): Promise<void> => {
    const beforeFirst = shownEntries()[0]?.key;
    anchorKey = beforeFirst;
    // The first rows, not only the first: an older page can fold the former first row into a
    // collapsed edit group (its element goes), and the next row still anchors the view.
    const anchors = Array.from(listEl?.children ?? []).slice(0, 8);
    let tops = anchors.map((el) => el.getBoundingClientRect().top);
    const scroller = listEl?.closest<HTMLElement>(".panel-body") ?? document.scrollingElement;
    const beforeHeight = scroller?.scrollHeight;
    const timeline = p.controller.timeline;
    let keepFocus = trigger !== undefined && document.activeElement === trigger;
    const onFocusIn = (e: FocusEvent): void => {
      if (e.target !== trigger) keepFocus = false;
    };
    // The viewer may scroll while the request runs: measure again, so that scroll is kept.
    const scrollTarget: EventTarget | null = scroller === document.scrollingElement ? document : scroller;
    const onScroll = (): void => {
      tops = anchors.map((el) => el.getBoundingClientRect().top);
    };
    scrollTarget?.addEventListener("scroll", onScroll, { passive: true });
    if (keepFocus) document.addEventListener("focusin", onFocusIn, true);
    try {
      await run();
    } finally {
      scrollTarget?.removeEventListener("scroll", onScroll);
      document.removeEventListener("focusin", onFocusIn, true);
    }
    if (frozen() || p.controller.timeline !== timeline || !section?.isConnected) return;
    if (scroller && anchors.length > 0) {
      const at = anchors.findIndex((el) => el.isConnected);
      const delta = at >= 0 ? (anchors[at] as Element).getBoundingClientRect().top - (tops[at] as number) : beforeHeight !== undefined ? scroller.scrollHeight - beforeHeight : 0;
      if (delta !== 0) scroller.scrollTop += delta;
    }
    if (!keepFocus) return;
    const retryId = onError();
    if (retryId !== undefined) section.querySelector<HTMLElement>(`[data-testid="${retryId}"]`)?.focus({ preventScroll: true });
    else if (more()) moreBtn?.focus({ preventScroll: true });
    else if (shownEntries()[0]?.key !== beforeFirst && listEl?.isConnected && listEl.firstElementChild instanceof HTMLElement) {
      const row = listEl.firstElementChild;
      if (!row.hasAttribute("tabindex")) row.tabIndex = -1;
      row.focus({ preventScroll: true });
    } else headEl?.focus({ preventScroll: true });
  };
  const loadOlder = (): void => {
    if (loadingOlder() || paging()) return;
    setLoadingOlder(true);
    void pageWithFocus(
      () => p.controller.loadOlder().finally(() => setLoadingOlder(false)),
      moreBtn,
      () => (historyFailed() ? "history-error-retry" : commentsFailed() ? "comments-error-retry" : undefined),
    );
  };
  const feed = (
    <>
      <Show
        when={historyFailed()}
        fallback={
          <Show when={more()}>
            <Button variant="secondary" size="sm" class="more" testid="feed-more" disabled={frozen()} busy={paging() || loadingOlder()} ref={(el) => (moreBtn = el)} onClick={loadOlder}>
              {paging() || loadingOlder() ? "Loading…" : "Load older"}
            </Button>
          </Show>
        }
      >
        <PageError
          what="history"
          testid="history-error"
          retry={(el) => void pageWithFocus(() => p.controller.loadMoreHistory(), el, () => (historyFailed() ? "history-error-retry" : undefined))}
          busy={paging()}
          disabled={frozen()}
        />
      </Show>
      <Show when={commentsFailed()}>
        <PageError
          what="comments"
          testid="comments-error"
          retry={(el) => void pageWithFocus(() => p.controller.loadMoreComments(), el, () => (commentsFailed() ? "comments-error-retry" : historyFailed() ? "history-error-retry" : undefined))}
          busy={commentsPaging()}
          disabled={frozen()}
        />
      </Show>
      <Show when={entries().length > 0} fallback={<Show when={!historyFailed()}><p class="muted">{loaded() ? "No activity yet." : "Loading…"}</p></Show>}>
        <ol class="history feed" data-testid="feed" ref={listEl}>
          <For each={rows()}>
            {(entry) =>
              entry.type === "slot" ? (
                <FeedGroup slot={entry} item={store.card?.id ?? ""} render={(member) => (member.type === "event" ? eventRow(member.event) : null)} />
              ) : entry.type === "comment" ? (
                threaded() && replyRoot(entry.comment, entry.event) === undefined ? (
                  <ThreadEntry env={threadEnv} root={entry.comment} seq={() => commentSeqs().get(entry.comment.id)} />
                ) : (
                  <li class="comment" data-testid="comment" data-id={entry.comment.id} data-seq={entry.event?.seq}>
                    <Show when={replyRoot(entry.comment, entry.event) !== undefined}>
                      <p class="muted" data-testid="orphan-reply">Reply to an earlier comment</p>
                    </Show>
                    {/* The same meta row as a thread's root, with no actions. */}
                    <Meta env={threadEnv} author={entry.comment.author} at={entry.at} surface={entry.comment.surface} />
                    {commentBody(entry.comment)}
                  </li>
                )
              ) : (
                eventRow(entry.event)
              )
            }
          </For>
        </ol>
      </Show>
    </>
  );
  const composer = () => (
    <form class="comment-form" data-testid="comment-form" onSubmit={post} ref={(el) => countEdits((form = el))}>
      {/* The rich input: `@` picks a member as a chip, stored as `@handle`. */}
      <LazyRichInput
        value={body()}
        onInput={setBody}
        directory={p.directory}
        waitingOn={waitingOn}
        label="Comment (markdown)"
        placeholder="Write a comment"
        testid="comment-text"
        size="comment"
        // Read-only while posting: text typed then would be cleared with the posted draft.
        readOnly={busy()}
        // A file pasted or dropped in the box (an image on the clipboard) joins the comment's attachments.
        onFiles={p.attach ? (chosen) => !(busy() || frozen()) && addCommentFiles(files(), chosen, setFiles, (text) => p.attach?.setNotice(text)) : undefined}
        onKeyDown={(e) => {
          // Ctrl or Cmd+Enter posts, as in the quick reply.
          if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
            e.preventDefault();
            form?.requestSubmit();
          }
        }}
      />
      <div class="editor-actions">
        <Show when={p.attach}>
          <CommentFiles files={files} setFiles={setFiles} disabled={() => busy() || frozen()} setNotice={(text) => p.attach?.setNotice(text)} />
        </Show>
        <span class="spacer" />
        <CommentSize text={body()} />
        <Button variant="primary" size="sm" type="submit" testid="comment-post" disabled={busy() || frozen() || body().trim() === "" || commentBytes(body()) > MAX_COMMENT_BYTES}>
          {busy() ? "Posting…" : "Post"}
        </Button>
      </div>
      <MentionNotes notes={notes()} />
    </form>
  );
  const projectPage = (): boolean => p.props.layout === "page" && p.props.kind === "project";
  return (
    <section class="item-section item-activity" aria-labelledby="item-activity-head" data-testid="activity-section" ref={section}>
      <div class="section-head">
        <h3 id="item-activity-head" tabindex="-1" ref={headEl}>
          {projectPage() ? "Project activity" : "Activity"}{" "}
          <span class="muted">
            <span data-testid="comment-count">{count()}</span> {count() === 1 ? "comment" : "comments"}
          </span>
        </h3>
      </div>
      {feed}
      <Show when={threadEnv.mayWrite()}>{composer()}</Show>
    </section>
  );
}

/**
 * One history entry of the feed: the headline on the meta line, further
 * changes below, a wait's question (shown like a comment), a status
 * message, an open revision diff.
 */
function HistoryEntry(p: {
  event: EventEnvelope;
  context: DescribeContext;
  parts: PartContext;
  now: Accessor<number>;
  controller: ItemController;
  openRevision: Accessor<number | null>;
  close: () => void;
  purge: (run: () => Promise<void>, busy: (value: boolean) => void) => Promise<boolean>;
  canPurge: boolean;
  /** Restores a revision's text as a new revision; absent: not offered. */
  restore?: ((text: string, busy: (value: boolean) => void) => Promise<boolean>) | undefined;
  /** The description as held now (restore is offered only for other text). */
  current: () => string;
  frozen: () => boolean;
  viewKind: "task" | "project";
  /** The board's agent by id, for the actor's badge. */
  agent?: (id: string) => Agent | undefined;
  /** The session's presence: the actor's dot, as a comment author has (null: no `presence`). */
  presence?: PresenceUi | null;
}): JSX.Element {
  const described = (): Described => describeEvent(p.event, p.context, p.viewKind);
  /** The revision this entry recorded (a description edit), if any. */
  const revision = (): number | undefined => {
    for (const row of described().rows) for (const part of row) if (part.t === "revision") return part.revision;
    return undefined;
  };
  return (
    <li class="history-entry" classList={{ "wait-entry": described().question !== undefined }} data-testid="history-entry" data-kind={p.event.kind} data-seq={p.event.seq}>
      <div class="history-line">
        {/* The actor's presence dot, as before a comment author (its name is the accessible text, never the color alone). */}
        <Show when={p.event.actor}>{(id) => <PresenceDot ui={p.presence ?? null} agent={{ id: id(), name: p.event.actor_name ?? id(), presence: p.agent?.(id())?.presence }} />}</Show>
        {/* A wait names its asker the way a comment names its author. */}
        <span class="history-actor">
          {redactText(described().question !== undefined && p.event.actor_name ? `@${p.event.actor_name}` : p.event.actor_name || "administrator")}
          {p.event.via === "local_admin" ? " (as local admin)" : ""}
        </span>
        {/* Who and through what: badge, delegate, surface. The lookups sit in the props, so a list that loads later names the parent too. */}
        <Show when={p.event.actor}>
          {(id) => <ActorTag agent={p.agent?.(id())} parent={p.event.actor_parent === undefined ? undefined : (p.agent?.(p.event.actor_parent) ?? p.event.actor_parent)} surface={p.event.surface} presence={p.presence ?? null} />}
        </Show>{" "}
        <span class="history-text">
          <Row parts={described().rows[0] ?? []} ctx={p.parts} />
        </span>
        <span class="spacer" />
        <time dateTime={new Date(p.event.at).toISOString()}>{ago(p.event.at, p.now())}</time>
      </div>
      <MoreRows described={described()} ctx={p.parts} />
      {/* A wait's question reads like a comment's body: agent-written markdown, built as DOM. */}
      {/* A structured wait shows its questions compactly instead (each header and prompt, options inline). */}
      <Show when={described().questions} fallback={<Show when={described().question}>{(question) => <Markdown text={question()} class="comment-body wait-question" testid="wait-question" />}</Show>}>
        {(questions) => <AskedQuestions questions={questions()} />}
      </Show>
      <Show when={described().message}>{(message) => <Markdown text={message()} class="history-message" testid="history-message" />}</Show>
      <Show when={revision() !== undefined && p.openRevision() === revision()}>
        <RevisionDiff source={p.controller} revision={revision() as number} close={p.close} purge={p.purge} canPurge={p.canPurge} restore={p.restore} current={p.current} frozen={p.frozen()} />
      </Show>
    </li>
  );
}

/** A failed page request, with a Retry. */
function PageError(props: { what: string; testid: string; retry: (button?: HTMLButtonElement) => void; busy: boolean; disabled?: boolean }): JSX.Element {
  let button: HTMLButtonElement | undefined;
  return (
    <p class="notice error page-error" role="alert" data-testid={props.testid}>
      <span>Could not load the {props.what}.</span>
      <Button variant="secondary" size="sm" testid={`${props.testid}-retry`} ref={(el) => (button = el)} disabled={props.disabled} busy={props.busy} onClick={() => props.retry(button)}>
        {props.busy ? "Loading…" : "Retry"}
      </Button>
    </p>
  );
}
