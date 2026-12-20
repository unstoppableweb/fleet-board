import { MAX_RELATIONS, type AgentRef, type MarkDuplicateResult } from "../api/types";
import { readRelatedItem, relationMembershipRefusal, type TypedTask } from "../relations";
import { conflictOwner, errorCode, errorReason, isNotMember } from "../store/itemController";
import type { RelationsProps } from "./Relations";

export { ItemPicker } from "./ItemPicker";

export type MarkError = { text: string; retry?: { task: TypedTask; label: string } } | null;

const NOT_SUBSCRIBED: Record<string, string> = {
  limit: "the subscriber limit",
  not_a_member: "not a member of its board",
  inactive: "inactive",
};

const agents = (list: readonly { agent: AgentRef; reason?: string }[] | readonly AgentRef[]): string =>
  list.map((entry) => ("agent" in entry ? `@${entry.agent.name}${entry.reason ? ` (${NOT_SUBSCRIBED[entry.reason] ?? entry.reason})` : ""}` : `@${entry.name}`)).join(", ");

export function duplicateFeedback(panel: RelationsProps, context: {
  name: (item: { board_id: string; number: number }) => string;
  details: (error: unknown) => Record<string, unknown>;
  otherBoard: (error: unknown, task: TypedTask) => boolean;
  markError: () => MarkError;
  setMarkError: (error: MarkError) => void;
}) {
  const { name, details, otherBoard, markError, setMarkError } = context;
  /** A refused mark in words (with the task to retry with, for a chain); null for errors the panel's notice reports. */
  const markRefusal = (error: unknown, typed: string, task: TypedTask): MarkError => {
    switch (errorReason(error)) {
      case "duplicate_chain": {
        const raw = details(error).canonical;
        const canonical = readRelatedItem(raw);
        if (canonical !== undefined) {
          const label = `${name(canonical)} ${canonical.title}`;
          const board = canonical.board_id === panel.boardId ? null : (panel.boardSlug(canonical.board_id) ?? canonical.board_id);
          return { text: `${typed} is itself a duplicate of ${label}. Mark this task a duplicate of that one instead.`, retry: { task: { ref: canonical.id, board, number: canonical.number }, label: name(canonical) } };
        }
        // Named by id (the daemon's form): retried by id, and named once read.
        const id = typeof raw === "string" ? raw : typeof (raw as { id?: unknown } | undefined)?.id === "string" ? (raw as { id: string }).id : undefined;
        if (id !== undefined) void nameCanonical(typed, id);
        return { text: `${typed} is itself a duplicate of another task. Mark this task a duplicate of that one instead.`, ...(id !== undefined ? { retry: { task: { ref: id, board: null, number: 0 }, label: "its canonical task" } } : {}) };
      }
      case "owner_only": {
        const owner = conflictOwner(error);
        return { text: owner ? `Only @${owner.name} or a board admin can mark this task a duplicate (the board's move policy).` : "Only a board admin can mark an unowned task a duplicate on this board (the board's move policy)." };
      }
      case "owner_mismatch":
        return { text: "The task's owner changed meanwhile: check who has it, then mark it again." };
      case "too_many_relations":
        return { text: `That passes the limit of ${String(details(error).limit ?? MAX_RELATIONS)}: ${typed} has that many duplicates already, or this task has more dependents than can be moved.` };
    }
    if (errorCode(error) === "not_found") return { text: `There is no task ${typed}.` };
    if (errorCode(error) === "invalid_request") return { text: error instanceof Error ? error.message : `This task cannot be marked a duplicate of ${typed}.` };
    if (isNotMember(error) && otherBoard(error, task)) return { text: relationMembershipRefusal(typed, "duplicate") };
    return null;
  };

  /** Names a chain's canonical (given by id) once read, unless the refusal shown changed meanwhile. */
  const nameCanonical = async (typed: string, id: string): Promise<void> => {
    const canonical = await panel.controller.lookupTask(id);
    const shown = markError();
    if (canonical === null || shown?.retry?.task.ref !== id) return;
    const board = canonical.board_id === panel.boardId ? null : (panel.boardSlug(canonical.board_id) ?? canonical.board_id);
    setMarkError({
      text: `${typed} is itself a duplicate of ${name(canonical)} ${canonical.title}. Mark this task a duplicate of that one instead.`,
      retry: { task: { ref: id, board, number: canonical.number }, label: name(canonical) },
    });
  };

  /** What a mark did, in a few lines. */
  const summary = (result: MarkDuplicateResult): string[] => {
    const of = name({ board_id: result.canonical.board_id, number: result.canonical.number });
    const lines = [`Marked as a duplicate of ${of}.`];
    if ((result.subscribed ?? []).length > 0) lines.push(`Subscribed to ${of}: ${agents(result.subscribed ?? [])}.`);
    if ((result.not_subscribed ?? []).length > 0) lines.push(`Not subscribed to ${of}: ${agents(result.not_subscribed ?? [])}.`);
    const moved = result.repointed ?? [];
    const kept = result.not_repointed ?? [];
    if (moved.length > 0) lines.push(`Moved ${moved.length === 1 ? "the dependent" : "the dependents"} ${moved.map((item) => name(item)).join(", ")} to ${of}.`);
    const cycles = kept.filter((entry) => entry.reason !== "not_a_member");
    const outside = kept.filter((entry) => entry.reason === "not_a_member");
    if (cycles.length > 0) lines.push(`Left ${cycles.map((entry) => name(entry.item)).join(", ")} depending on this task (moving would make a cycle).`);
    if (outside.length > 0) lines.push(`Left ${outside.map((entry) => name(entry.item)).join(", ")} depending on this task (moving needs membership of ${outside.length === 1 ? "its board" : "their boards"}).`);
    return lines;
  };

  return { markRefusal, summary };
}
