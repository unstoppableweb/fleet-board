import { isApiError } from "../api/client";
import { cursorSeq, cursorStoreId, type Cursor, type EventEnvelope, type MilestoneCounts, type MilestoneRow, type Rpc } from "../api/types";
import { readChanges } from "../history";
import { eventItemId } from "./activity";
import type { MilestoneMap } from "./milestoneNames";

const TASK_EVENTS = new Set(["item_created", "item_updated", "owner_changed", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed"]);
const MILESTONE_CATALOG_EVENTS = new Set(["project_milestone_created", "project_milestone_renamed", "project_milestone_deleted", "project_milestones_reordered"]);
const MILESTONE_TASK_EVENTS = new Set(["item_created", "item_updated", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed"]);
const MILESTONE_UPDATE_FIELDS = new Set(["status_id", "status", "status_category", "milestone_id", "project_id"]);
const EMPTY_COUNTS: MilestoneCounts = { scope: 0, started: 0, completed: 0 };

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null;
}

/** Whether an event belongs to the project by its own data, as the daemon's project activity does (the project at event time, or the one a move left). */
export function inProjectScope(event: EventEnvelope, project: string): boolean {
  const data = isRecord(event.data) ? event.data : {};
  if (event.kind === "item_deleted") return data.project_id === project;
  if (data.departure !== true && isRecord(data.item) && data.item.project_id === project) return true;
  return readChanges(data)?.some((change) => change.field === "project_id" && change.from?.id === project) ?? false;
}

export function projectTasksDirty(event: EventEnvelope, board: string, project: string, taskIds: ReadonlySet<string>): boolean {
  if (event.kind === "statuses_reordered" || event.kind === "column_reranked") return event.board === board;
  if (!TASK_EVENTS.has(event.kind)) return false;
  const id = eventItemId(event);
  if (id === undefined || id === project) return false;
  if (taskIds.has(id)) return true;
  return inProjectScope(event, project);
}

export function projectMilestoneEventMatches(event: EventEnvelope, project: string): boolean {
  if (!MILESTONE_CATALOG_EVENTS.has(event.kind)) return false;
  return (isRecord(event.data) && event.data.project_id === project) || event.item === project;
}

export function projectMilestonesDirty(event: EventEnvelope, board: string, project: string, taskIds: ReadonlySet<string>): boolean {
  if (MILESTONE_CATALOG_EVENTS.has(event.kind)) return projectMilestoneEventMatches(event, project);
  if (event.kind === "status_updated" || event.kind === "status_deleted") return event.board === board;
  if (!MILESTONE_TASK_EVENTS.has(event.kind)) return false;
  const id = eventItemId(event);
  if (id === undefined || id === project) return false;
  if (!taskIds.has(id) && !inProjectScope(event, project)) return false;
  if (event.kind === "item_updated") {
    const data = isRecord(event.data) ? event.data : {};
    const fields = Array.isArray(data.fields) ? data.fields : null;
    const changes = readChanges(data);
    if (
      fields !== null &&
      !fields.some((f) => typeof f === "string" && MILESTONE_UPDATE_FIELDS.has(f)) &&
      !(changes?.some((c) => MILESTONE_UPDATE_FIELDS.has(c.field)) ?? false)
    ) {
      return false;
    }
  }
  return true;
}

export class ProjectMilestonesController {
  rows: readonly MilestoneRow[] = [];
  unassigned: MilestoneCounts = EMPTY_COUNTS;
  loaded = false;
  failed = false;
  hidden = false;
  busy = false;
  private inFlight = false;
  private dirty = false;
  private disposed = false;
  private generation = 0;
  private minGeneration = 0;
  private appliedGeneration = 0;
  private lastCursor: Cursor | null = null;
  private timer: ReturnType<typeof setTimeout> | undefined;
  private requestAbort: AbortController | null = null;
  private listeners = new Set<() => void>();

  constructor(
    private readonly rpc: Rpc,
    private readonly project: () => string,
    private readonly onUnauthorized?: () => void,
    private readonly debounceMs = 250,
    private readonly names?: MilestoneMap,
  ) {}

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private emit(): void {
    for (const fn of this.listeners) fn();
  }

  load(reset = false): Promise<void> {
    clearTimeout(this.timer);
    this.timer = undefined;
    if (this.disposed) return Promise.resolve();
    if (reset) {
      this.minGeneration = ++this.generation;
      this.lastCursor = null;
      this.hidden = false;
      this.requestAbort?.abort();
    }
    if (this.inFlight) {
      this.dirty = true;
      return Promise.resolve();
    }
    return this.run();
  }

  schedule(): void {
    if (this.disposed || this.hidden) return;
    if (this.inFlight) {
      this.dirty = true;
      return;
    }
    if (this.timer !== undefined) return;
    this.dirty = true;
    this.timer = setTimeout(() => {
      this.timer = undefined;
      if (!this.disposed) void this.run();
    }, this.debounceMs);
  }

  private async run(): Promise<void> {
    if (this.disposed || this.inFlight) return;
    this.dirty = false;
    this.inFlight = true;
    this.busy = true;
    const gen = ++this.generation;
    const abort = new AbortController();
    this.requestAbort = abort;
    this.emit();
    try {
      const res = await this.rpc("list_project_milestones", { project: this.project() }, abort.signal);
      if (this.disposed || abort.signal.aborted) return;
      if (gen < this.minGeneration || gen < this.appliedGeneration) return;
      const seq = cursorSeq(res.cursor);
      if (this.lastCursor !== null && cursorStoreId(this.lastCursor) === cursorStoreId(res.cursor) && seq < cursorSeq(this.lastCursor)) {
        return;
      }
      this.appliedGeneration = gen;
      this.lastCursor = res.cursor;
      const rows = res.milestones.filter((row) => !this.names?.isDeletedAfter(row.milestone.id, seq));
      for (const row of rows) this.names?.note(row.milestone.id, row.milestone.name, seq);
      this.rows = rows;
      this.unassigned = res.unassigned;
      this.failed = false;
      this.hidden = false;
      this.loaded = true;
    } catch (err) {
      if (this.disposed || abort.signal.aborted) return;
      if (isApiError(err) && err.code === "unauthorized") {
        this.onUnauthorized?.();
        return;
      }
      if (gen < this.minGeneration) return;
      if (isApiError(err) && err.code === "not_found") {
        this.rows = [];
        this.unassigned = EMPTY_COUNTS;
        this.hidden = true;
        this.failed = false;
        this.loaded = true;
      } else {
        this.failed = true;
        this.loaded = true;
      }
    } finally {
      if (this.requestAbort === abort) this.requestAbort = null;
      this.inFlight = false;
      this.busy = false;
      this.emit();
      if (this.dirty && this.timer === undefined && !this.disposed) {
        void this.run();
      }
    }
  }

  dispose(): void {
    this.disposed = true;
    clearTimeout(this.timer);
    this.timer = undefined;
    this.requestAbort?.abort();
    this.listeners.clear();
  }
}
