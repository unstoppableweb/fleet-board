import type { EventEnvelope } from "../api/types";
import { readChanges } from "../history";
import { eventItemId } from "./activity";

const TASK_EVENTS = new Set(["item_created", "item_updated", "owner_changed", "item_moved", "item_claimed", "item_released", "item_deleted", "item_board_changed"]);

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
