// Shared helpers for lazy multi-board views: one multiplexed event stream
// (`MultiBoardStream`) and the hosted item panel (`MultiBoardItemPanel`).
import { createMemo, createSignal, type Accessor, type JSX } from "solid-js";
import { reloadOnAccessEnd } from "../accessEnd";
import { errorCode, isApiError, type ApiClient } from "../api/client";
import { EventStream, type ConnectionState } from "../api/sse";
import {
  cursorSeq,
  isPrivateCursor,
  CROSS_BOARD_DEPENDENCIES_FEATURE,
  ITEM_DUE_FEATURE,
  ITEM_FIELDS_FEATURE,
  MENTIONS_FEATURE,
  OWNER_GUARD_FEATURE,
  RELATIONS_FEATURE,
  type Agent,
  type BoardInfo,
  type BoardSummary,
  type EventEnvelope,
  type ItemKind,
  type Rpc,
} from "../api/types";
import { allowsBoardSelfJoin, hasAttachments, hasDependencies, hasSubscriptionLevels, hasTitleSearch } from "../features";
import { waitingEntry, type Identity } from "../session";
import type { BoardController } from "../store/controller";
import { ItemPanel } from "./BoardView";
import type { BoardSlugs } from "./boardSlugs";
import { allBoards } from "./BoardPicker";
import type { View } from "./bridge";
import type { PageWalk } from "./itemOpener";
import type { PresenceUi } from "./Presence";
import { hasPullRequests } from "./PullRequests";

/** A board loaded in a multi-board view (its controller and reactive store bridge). */
export interface BoardEntry {
  id: string;
  controller: BoardController;
  view: View;
}

const GRANT_CHECK_MS = 15_000;
const MAX_GRANT_PROBE_MS = 5 * 60_000;
const grantBackoff = (delay: number): number => Math.min(MAX_GRANT_PROBE_MS, delay * 2);

/** Reads board access with backoff. The handle advances a grant seq or cancels without one. */
export function readScopedBoard(
  lookup: () => Promise<BoardInfo> | undefined,
  settled: ((info?: BoardInfo) => void) | undefined,
  delay: number,
  retries = Infinity,
  seq = 0,
) {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const read = (): void => {
    const started = seq;
    void lookup()?.then((info) => settled?.(info), (error: unknown) => {
      if (!settled) return;
      if (started !== seq) return read();
      const code = errorCode(error);
      if (retries-- > 0 && code !== "not_found" && code !== "forbidden" && code !== "unauthorized" &&
          (!isApiError(error) || error.retryable || error.status >= 500)) {
        timer = setTimeout(read, delay);
        delay = grantBackoff(delay);
      } else settled();
    });
  };
  read();
  return (grant?: number): void => {
    if (grant === undefined) {
      settled = undefined;
      clearTimeout(timer);
    } else seq = Math.max(seq, grant);
  };
}

export interface MultiBoardStreamOptions<E extends BoardEntry> {
  client: ApiClient;
  entries: {
    get: (id: string) => E | undefined;
    values: () => Iterable<E>;
  };
  presence: PresenceUi | null;
  hasInbox: boolean;
  /** Fall back to `events_after` polling when SSE slots are full. */
  poll?: boolean;
  onState: (state: ConnectionState) => void;
  onUnauthorized: () => void;
  /** View handler after the board controller and before the panel listeners. */
  onEvent: (envelope: EventEnvelope, entry: E | undefined) => void;
  onBoards?: (boards: BoardSummary[]) => void;
  /** Extra handler after a stream reset has queued every board's controller reset. */
  onReset?: () => void;
}

/**
 * One event stream carrying several boards: restarts as boards load, reload or
 * drop, resuming from the stream's position or an older snapshot cursor of a
 * newly loaded board.
 */
export class MultiBoardStream<E extends BoardEntry> {
  private stream: EventStream | null = null;
  private position: string | null = null;
  private readonly fresh = new Set<E>();
  private readonly awaiting = new Map<E, { promise: Promise<void>; settle: (read?: Promise<void>) => void }>();
  private readonly discovering = new Map<string, ReturnType<typeof readScopedBoard>>();
  private readonly probes = new Map<E, { next: number; delay: number }>();
  private readonly taps = new Set<(event: EventEnvelope) => void>();
  private readonly reloads = new Map<E, Set<() => void>>();
  private grantCheck?: ReturnType<typeof setTimeout>;
  private inventory?: Set<string>;
  private restartQueued = false;
  private disposed = false;

  constructor(private readonly opts: MultiBoardStreamOptions<E>) {}

  /** Subscribes a panel to stream events; returns the unsubscribe. */
  tap = (fn: (event: EventEnvelope) => void): (() => void) => {
    this.taps.add(fn);
    return () => this.taps.delete(fn);
  };

  /** Subscribes a panel to snapshots of `entry`; returns the unsubscribe. */
  onReload = (entry: E, fn: () => void): (() => void) => {
    let own = this.reloads.get(entry);
    if (own === undefined) this.reloads.set(entry, (own = new Set()));
    own.add(fn);
    return () => own.delete(fn);
  };

  /** Wires `entry.controller.onReloaded` to this stream; returns the unsubscribe. */
  attach(
    entry: E,
    hooks?: {
      onSubsequent?: () => void;
      onAny?: () => void;
    },
  ): () => void {
    this.discovering.get(entry.id)?.();
    this.discovering.delete(entry.id);
    let first = true;
    return entry.controller.onReloaded(() => {
      this.finish(entry);
      this.fresh.add(entry);
      for (const reload of this.reloads.get(entry) ?? []) reload();
      if (!first) hooks?.onSubsequent?.();
      first = false;
      hooks?.onAny?.();
      this.queueRestart();
    });
  }

  /** Removes a dropped board from stream bookkeeping. */
  drop(entry: E): void {
    this.reloads.delete(entry);
    this.finish(entry);
    this.fresh.delete(entry);
  }

  /** Drops suspended entries outside the current inventory, except the open panel's board. */
  pruneUnavailable(keep: E | undefined, drop: (entry: E) => void): void {
    for (const entry of this.opts.entries.values()) {
      if (entry !== keep && entry.controller.store.boardUnavailable && this.inventory?.has(entry.id) === false) drop(entry);
    }
  }

  /** Coalesces stream restarts within one microtask. */
  queueRestart(): void {
    if (this.restartQueued || this.disposed) return;
    this.restartQueued = true;
    queueMicrotask(() => {
      this.restartQueued = false;
      if (!this.disposed) this.start();
    });
  }

  dispose(): void {
    this.disposed = true;
    for (const entry of this.awaiting.keys()) this.finish(entry);
    for (const cancel of this.discovering.values()) cancel();
    this.discovering.clear();
    clearTimeout(this.grantCheck);
    this.grantCheck = undefined;
    this.stream?.close();
    this.stream = null;
  }

  private start(): void {
    if (this.stream !== null) this.position = this.stream.resumePoint;
    this.stream?.close();
    this.stream = null;
    const entries = [...this.opts.entries.values()];
    const hosted = this.opts.poll && !allowsBoardSelfJoin(this.opts.client.manifest?.features);
    if (hosted) this.scheduleGrantCheck();
    const ready: E[] = [];
    for (const entry of entries) {
      if (!entry.controller.isDisposed && !entry.controller.store.boardUnavailable && entry.controller.store.cursor !== null && !this.awaiting.has(entry)) {
        ready.push(entry);
      }
    }
    let after = this.position;
    // A private polling continuation has no comparable event sequence.
    const rewind = this.fresh.size > 0 && after !== null && isPrivateCursor(after);
    if (rewind) after = null;
    for (const entry of ready) {
      const cursor = entry.controller.store.cursor;
      if (cursor !== null && (after === null || ((rewind || this.fresh.has(entry)) && cursorSeq(cursor) < cursorSeq(after)))) after = cursor;
    }
    this.fresh.clear();
    if (ready.length === 0 || after === null) return;
    this.position = after;
    // The daemon scopes an unfiltered hosted stream to current grants.
    const all = (hosted ? entries : ready).length > 200;
    const boards = all ? [] : ready.map((entry) => entry.id);
    const localFilter = all && !hosted ? new Set(ready.map((entry) => entry.id)) : null;
    const query = boards.map((id) => `board=${encodeURIComponent(id)}`).join("&");
    const presenceStream = this.opts.presence !== null && !this.opts.hasInbox;
    this.stream = new EventStream({
      token: this.opts.client.token,
      resetOnSelectorNotFound: true,
      path: query === "" ? "/api/v1/events" : `/api/v1/events?${query}`,
      after,
      ...(this.opts.poll ? { poll: (cursor: string, limit: number, signal: AbortSignal) => this.opts.client.rpc("events_after", { after: cursor, boards, limit, budgeted: true }, signal) } : {}),
      presence: presenceStream,
      handlers: {
        ...(presenceStream && this.opts.presence !== null ? this.opts.presence.handlers : {}),
        connected: () => {
          if (presenceStream) this.opts.presence?.handlers.connected();
          this.opts.client.onStreamConnected?.();
        },
        event: (envelope) => {
          this.opts.client.onBoardsChanged?.(envelope);
          const id = envelope.board;
          const entry = id === undefined ? undefined : this.opts.entries.get(id);
          const self = this.opts.client.agent?.id;
          if (hosted && id !== undefined && envelope.kind === "member_joined" && self !== undefined &&
              (envelope.data as { agent?: { id?: string } } | null)?.agent?.id === self) {
            if (entry === undefined) this.discoverGrant(id, envelope.seq);
            else if (envelope.seq > entry.controller.store.lastSeq) this.refreshGrants(entry);
          }
          if (all && (entry === undefined || localFilter?.has(entry.id) === false)) return;
          if (entry?.controller.store.cursor != null) entry.controller.applyEvent(envelope);
          this.opts.onEvent(envelope, entry);
          for (const tap of this.taps) {
            try {
              tap(envelope);
            } catch {
              /* A panel cannot interrupt the stream. */
            }
          }
        },
        reset: () => {
          this.stream?.close();
          this.stream = null;
          this.position = null;
          this.fresh.clear();
          this.opts.client.onBoardsChanged?.();
          for (const entry of this.opts.entries.values()) {
            if (!entry.controller.store.boardUnavailable || this.awaiting.has(entry)) this.refresh(entry, true);
          }
          this.opts.onReset?.();
        },
        state: this.opts.onState,
        unauthorized: this.opts.onUnauthorized,
      },
    });
  }
  private discoverGrant(id: string, seq: number): void {
    const pending = this.discovering.get(id);
    if (pending) return pending(seq);
    const onBoards = this.opts.onBoards;
    if (this.disposed || !onBoards || this.discovering.size >= 200) return;
    this.discovering.set(id, readScopedBoard(
      () => this.opts.client.rpc("get_board", { board: id }),
      (info) => {
        this.discovering.delete(id);
        if (info) {
          const retained = [...this.opts.entries.values()];
          onBoards([info.board]);
          this.refreshGrants(undefined, true, retained);
        }
      },
      GRANT_CHECK_MS, Infinity, seq,
    ));
  }

  // All-board subscriptions cannot report loss of a specific selector.
  private scheduleGrantCheck(): void {
    this.grantCheck ??= setTimeout(async () => {
      const check = this.grantCheck;
      const boards = await allBoards(this.opts.client).catch(() => undefined);
      if (this.grantCheck !== check) return;
      this.grantCheck = undefined;
      this.scheduleGrantCheck();
      if (boards === undefined) return;
      const entries = [...this.opts.entries.values()];
      const inventory = new Set(boards.map((board) => board.id));
      const previous = this.inventory ?? new Set(entries.map((entry) => entry.id));
      const lost = [...previous].some((id) => !inventory.has(id));
      const changed = lost || inventory.size !== previous.size;
      if (changed || this.inventory === undefined) this.inventory = inventory;
      if (changed) {
        this.opts.client.onBoardsChanged?.();
        this.opts.onBoards?.(boards);
      }
      for (const entry of entries) {
        if (entry.controller.isDisposed) continue;
        const unavailable = entry.controller.store.boardUnavailable;
        if (inventory.has(entry.id)) {
          this.probes.delete(entry);
          if (unavailable || changed) this.refresh(entry, lost);
        } else if ((changed && !unavailable) || (previous.has(entry.id) && this.awaiting.has(entry))) {
          this.refresh(entry, lost);
        } else if (!this.awaiting.has(entry)) {
          this.checkOmitted(entry);
        }
      }
    }, GRANT_CHECK_MS);
  }

  load(entry: E, reset = false, supersede = false): Promise<void> {
    if (entry.controller.isDisposed) return Promise.resolve();
    const pending = this.awaiting.get(entry);
    if (pending !== undefined && !supersede) return pending.promise;
    this.probes.delete(entry);
    let settle!: (read?: Promise<void>) => void;
    const promise = pending?.promise ?? new Promise<void>((resolve) => { settle = resolve; });
    const active = { promise, settle: pending?.settle ?? settle };
    this.awaiting.set(entry, active);
    const read = reset ? entry.controller.reset() : entry.controller.load();
    const done = (): void => {
      if (this.awaiting.get(entry) === active) this.finish(entry, read);
    };
    void read.then(done, done);
    return promise;
  }

  private finish(entry: E, read?: Promise<void>): void {
    this.probes.delete(entry);
    this.awaiting.get(entry)?.settle(read);
    this.awaiting.delete(entry);
  }

  private refresh(entry: E, supersede = false): void {
    void this.load(entry, true, supersede).catch(() => undefined);
  }

  private refreshGrants(changed?: E, readable = true, entries = this.opts.entries.values()): void {
    if (this.disposed) return;
    if (changed !== undefined) {
      if (readable) this.refresh(changed, true);
      else {
        this.finish(changed);
        if (changed.controller.store.board()) reloadOnAccessEnd(this.opts.client.rpc);
        changed.controller.suspendGrant();
      }
    }
    for (const entry of entries) {
      if (!entry.controller.store.boardUnavailable) this.refresh(entry, !readable);
    }
  }

  // Scoped reads confirm access for boards outside the capped inventory.
  private checkOmitted(entry: E): void {
    const probe = this.probes.get(entry) ?? { next: 0, delay: GRANT_CHECK_MS };
    if (Date.now() < probe.next) return;
    probe.next = Infinity;
    this.probes.set(entry, probe);
    const confirmed = (readable?: boolean): void => {
      if (this.disposed || this.probes.get(entry) !== probe) return;
      const unavailable = entry.controller.store.boardUnavailable;
      if (!unavailable || readable === true) this.probes.delete(entry);
      else {
        probe.delay = grantBackoff(probe.delay);
        probe.next = Date.now() + probe.delay;
      }
      if (readable === unavailable) this.refreshGrants(entry, readable);
    };
    void this.opts.client.rpc("get_board", { board: entry.id }).then(
      () => confirmed(true),
      (error: unknown) => confirmed(errorCode(error) === "not_found" ? false : undefined),
    );
  }
}

export function createMultiBoardPanelState(client: ApiClient) {
  const [joining, setJoining] = createSignal(false);
  const attachments = hasAttachments(client.manifest)
    ? { upload: client.uploadAttachment.bind(client), download: client.downloadAttachment.bind(client) }
    : undefined;
  return { joining, setJoining, attachments };
}

export interface MultiBoardItemPanelProps<E extends BoardEntry> {
  client: ApiClient;
  identity: Identity;
  entry: E;
  stream: MultiBoardStream<E>;
  streamState: Accessor<ConnectionState>;
  state: ReturnType<typeof createMultiBoardPanelState>;
  number: number;
  mount: number;
  kind: ItemKind;
  addressBoard?: string;
  waitingSlug?: string;
  slug: () => string;
  boardSlug: BoardSlugs;
  rpc?: Rpc;
  agents: Accessor<Agent[] | undefined>;
  presence: PresenceUi | null;
  notify: (text: string) => void;
  onLabelsTick?: () => void;
  relocate: (board: string, number: number, slug?: string) => void;
  close: () => void;
  layout?: "page" | "peek" | "pane";
  busy?: (count: () => number) => void;
  walk?: PageWalk;
  shown?: (up: boolean) => void;
  expand?: () => void;
  deleted: (ref: string) => void;
  remount: () => void;
  onUnauthorized: () => void;
}

/** Hosts `ItemPanel` for one board in a multi-board view (feature flags, membership, join and stream hooks). */
export function MultiBoardItemPanel<E extends BoardEntry>(props: MultiBoardItemPanelProps<E>): JSX.Element {
  const manifest = props.client.manifest;
  const store = props.entry.controller.store;
  const requiresGrant = !allowsBoardSelfJoin(manifest?.features);
  const { joining, setJoining, attachments } = props.state;
  const member = createMemo(() => {
    props.entry.view.board();
    return store.member;
  });
  const admin = createMemo(() => {
    props.entry.view.board();
    return store.roles && requiresGrant ? store.admin === true && !store.membershipFailed : store.admin;
  });
  return (
    <ItemPanel
      number={props.number}
      mount={props.mount}
      boardId={props.entry.id}
      boardUnavailable={(props.entry.view.board(), store.boardUnavailable)}
      retryBoard={() => props.stream.load(props.entry, true)}
      membershipFailed={requiresGrant && (props.entry.view.board(), store.membershipFailed)}
      retryMembership={() => props.entry.controller.retryMembership()}
      addressBoard={props.addressBoard}
      waitingSlug={props.waitingSlug}
      slug={props.slug}
      board={() => (props.entry.view.board(), store.boardUnavailable || store.boardDeleted ? null : store.board() ?? (store.reloading ? props.boardSlug.identity?.(props.entry.id) ?? null : null))}
      estimateScale={() => {
        props.entry.view.board();
        return store.board()?.estimate_scale;
      }}
      kind={props.kind}
      rpc={props.rpc ?? props.client.rpc}
      self={props.client.agent?.id ?? null}
      member={member}
      membershipConfirmed={(props.entry.view.board(), store.membershipConfirmed)}
      membershipMark={() => store.membershipMark}
      refusedNotMember={(mark) => props.entry.controller.refusedNotMember(mark)}
      admin={admin}
      refusedNotAdmin={(mark) => props.entry.controller.refusedNotAdmin(mark)}
      pullRequests={hasPullRequests(manifest)}
      dependencies={hasDependencies(manifest)}
      due={manifest?.features.includes(ITEM_DUE_FEATURE) ?? false}
      fields={manifest?.features.includes(ITEM_FIELDS_FEATURE) ?? false}
      subscriptionLevels={hasSubscriptionLevels(manifest)}
      waiting={waitingEntry(props.identity, manifest?.features ?? null) !== "hidden"}
      account={props.identity}
      ownerGuard={manifest?.features.includes(OWNER_GUARD_FEATURE) ?? false}
      mentions={manifest?.features.includes(MENTIONS_FEATURE) ?? false}
      relations={manifest?.features.includes(RELATIONS_FEATURE) ?? false}
      crossBoardDependencies={manifest?.features.includes(CROSS_BOARD_DEPENDENCIES_FEATURE) ?? false}
      boardSlug={props.boardSlug}
      features={manifest?.features}
      titleSearch={hasTitleSearch(manifest)}
      attachmentQuota={manifest?.limits?.attachment_board_quota_bytes}
      relocate={props.relocate}
      onMoved={(fn) => props.entry.controller.onMoved(fn)}
      streamState={props.streamState}
      attachments={attachments}
      join={() => {
        if (joining()) return;
        setJoining(true);
        props.entry.controller.join().then(
          () => setJoining(false),
          (e: unknown) => {
            setJoining(false);
            if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
            else if (!(isApiError(e) && e.code === "forbidden")) props.notify(`Could not join board ${props.slug()}: ${e instanceof Error ? e.message : "error"}`);
          },
        );
      }}
      joining={joining}
      label={(id) => store.label(id)}
      labelsTick={() => {
        props.onLabelsTick?.();
        props.entry.view.labels();
      }}
      labelCatalog={() => store.labels()}
      agents={props.agents}
      presence={props.presence}
      tap={props.stream.tap}
      onReload={(fn) => props.stream.onReload(props.entry, fn)}
      close={props.close}
      layout={props.layout}
      busy={props.busy}
      walk={props.walk}
      shown={props.shown}
      expand={props.expand}
      deleted={props.deleted}
      remount={props.remount}
      onUnauthorized={props.onUnauthorized}
    />
  );
}
