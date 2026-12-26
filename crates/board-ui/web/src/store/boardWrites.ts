// Writes used by the lazy create form, property picker and board settings.
import { cursorSeq, type ItemId, type Priority } from "../api/types";
import { conflictReason, failed, isAdminRequired, isNotMember, type BoardController, type CreateDraft, type CreateResult, type InstructionsSave, type MoveResult } from "./controller";

/**
 * Sets a card's priority (the quick picker) optimistically, under the
 * caller's idempotency key: the card shows it at once; the answer and the
 * item's events then apply by version, and a refusal puts back the newest
 * priority the board knows (`not_a_member` also shows the join prompt).
 * The write carries `ifVersion` (the pickers' write queue passes the
 * item's version), so a change by another client meanwhile is a conflict.
 */
export async function setPriority(controller: BoardController, task: ItemId, priority: Priority, key: string, ifVersion: number): Promise<MoveResult> {
  const token = controller.isDisposed ? undefined : controller.store.beginPriority(task, priority);
  if (token === undefined) return failed(new Error("item is unavailable"));
  const acceptCursor = controller.captureWrite();
  const membership = controller.store.membershipMark;
  try {
    const result = await controller.call("update_item", { item: task, priority, if_version: ifVersion }, undefined, { idempotency_key: key });
    // After a reload the snapshot (and the write's own event) decide.
    const current = acceptCursor(result.cursor);
    controller.store.settlePriority(task, token, current ? { card: result.item, seq: cursorSeq(result.cursor) } : undefined);
    return { ok: true };
  } catch (error) {
    controller.store.settlePriority(task, token);
    if (isNotMember(error) && !controller.isDisposed) controller.store.markNotMember(membership);
    return failed(error);
  }
}

/**
 * Creates an item of the view's kind on this board (`create_item`) under
 * the caller's idempotency key, so a retry of the same draft (a double
 * submit, a lost answer) creates one item. The answer's card is merged by
 * version, like a fetched item, and the `item_created` event, whichever
 * arrives first, places it once and counts it once: only the event moves
 * the column's total. A refusal for want of membership shows the join
 * prompt.
 */
export async function createItem(controller: BoardController, params: CreateDraft, key: string): Promise<CreateResult> {
  if (controller.isDisposed) return { ok: false, notMember: false, error: new Error("the board view is closed") };
  const acceptCursor = controller.captureWrite();
  const membership = controller.store.membershipMark;
  try {
    const result = await controller.call("create_item", { ...params, board: controller.boardRef, kind: controller.kind }, undefined, { idempotency_key: key });
    if (acceptCursor(result.cursor)) controller.store.applyFetchedItem(result.item, result.cursor);
    return { ok: true, item: result.item, written: result };
  } catch (error) {
    const notMember = isNotMember(error);
    if (notMember && !controller.isDisposed) controller.store.markNotMember(membership);
    return { ok: false, notMember, error };
  }
}

/**
 * Saves the board's instructions, edited from `baseVersion`. With
 * `guarded` (the daemon announces `board.instructions_edit`) it is one
 * write, `update_board { instructions, if_instructions_version }`: a change
 * since the editor's base (another save, an agent's append) is refused
 * with `conflict/instructions_version_mismatch`, and the board is then read
 * for the newer text (the caller keeps the draft). An older daemon has no
 * precondition, so the board is read first and a newer version is a
 * conflict; that check and the write are two requests, so a change landing
 * between them is not caught.
 */
export async function saveInstructions(controller: BoardController, text: string, baseVersion: number, guarded = false): Promise<InstructionsSave> {
  if (controller.isDisposed) throw new Error("the board view is closed");
  const acceptCursor = controller.captureWrite();
  const membership = controller.store.membershipMark;
  const newer = async (): Promise<InstructionsSave> => {
    const current = await controller.call("get_board", { board: controller.boardRef });
    if (acceptCursor(current.cursor)) controller.store.applyBoard(current.board);
    return { ok: false, version: current.board.instructions_version, text: current.board.instructions };
  };
  if (!guarded) {
    const pre = await newer();
    if (pre.version !== baseVersion) return pre;
  }
  let result;
  try {
    result = await controller.call("update_board", { board: controller.boardRef, instructions: text, ...(guarded ? { if_instructions_version: baseVersion } : {}) });
  } catch (error) {
    if (isAdminRequired(error) && !controller.isDisposed) controller.store.markNotAdmin(membership);
    if (guarded && conflictReason(error) === "instructions_version_mismatch") return newer();
    throw error;
  }
  if (acceptCursor(result.cursor)) controller.store.applyBoard(result.board);
  return { ok: true, version: result.board.instructions_version };
}
