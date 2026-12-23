import { errorCode, errorReason } from "../api/client";
import type { CommentWritten, ItemCard } from "../api/types";
import { DraftKey } from "../draftKey";
import { ReloadPendingError, type ItemController } from "./itemController";

const questionChanged = "The question changed. Read the new question first.";
const itemChanged = "The item changed. Check it, then send again.";
const needsVersionCheck = "This reply needs a daemon that checks the item version. Use the comment box.";

export const waitIdentity = (card: ItemCard | null | undefined): string =>
  [card?.wait_id, card?.waiting_on?.id, card?.waiting_by?.id, card?.waiting_since, card?.waiting_question].map((part) => part ?? "").join("\n");

export interface ReplyDraft {
  wait: string;
  text: string;
  key: DraftKey;
}

export function editReplyDraft(drafts: readonly ReplyDraft[], wait: string, text: string): ReplyDraft {
  return { wait, text, key: drafts.find((draft) => draft.wait === wait)?.key ?? new DraftKey() };
}

/** Saves a wait's draft in the page's drafts under `key` (blank text is not saved) and returns the drafts kept there. */
export function saveReplyDraft(drafts: Map<string, readonly ReplyDraft[]>, key: string, wait: string, next?: ReplyDraft): ReplyDraft[] {
  const updated = (drafts.get(key) ?? []).filter((draft) => draft.wait !== wait);
  if (next !== undefined && next.text.trim() !== "") updated.push(next);
  if (updated.length === 0) drafts.delete(key);
  else drafts.set(key, updated);
  return updated;
}

export type BlankText = { wait: string; text: string } | null;

/** The blank text the editor keeps as typed after a save (it is never saved); a save for another wait leaves it alone. */
export function blankAfterSave(blank: BlankText, wait: string, next?: ReplyDraft): BlankText {
  if (next !== undefined) return next.text.trim() === "" ? { wait, text: next.text } : null;
  return blank?.wait === wait ? null : blank;
}

export function quickReplyReadOnly(frozen: boolean, sending: boolean, posted: boolean, earlier: boolean): boolean {
  return frozen || sending || posted || earlier;
}

export async function sendQuickReply(controller: ItemController, draft: ReplyDraft, agent: string | null, features: readonly string[] | undefined): Promise<CommentWritten> {
  if (!features?.includes("comment.if_version")) throw new Error(needsVersionCheck);
  const timeline = controller.timeline;
  const since = controller.rpc?.access?.generation;
  const preflight = async () => {
    const read = await controller.repull(true);
    if (!read || controller.timeline !== timeline) throw new ReloadPendingError();
    return read;
  };
  const newer = (version: number): boolean => (controller.store.card?.version ?? version) > version;
  let read = await preflight();
  if (newer(read.version)) read = await preflight();
  const matches = (card: ItemCard): boolean => agent !== null && card.waiting_on?.id === agent && !card.waiting_questions?.length && waitIdentity(card) === draft.wait;
  // A read still behind the panel decides nothing (checked first); only a fresh read that shows another question settles the key.
  if (newer(read.version)) throw new Error(itemChanged);
  if (!matches(read)) {
    draft.key.settle();
    throw new Error(questionChanged);
  }
  const { key, params: version } = draft.key.sent(draft.text, read.version);
  // A bound version ahead of this verified read is not sent: a new attempt follows.
  if (version > read.version) {
    draft.key.settle(key);
    throw new Error(itemChanged);
  }
  // The reply is not posted after an access end; the draft stays.
  if (controller.rpc?.access?.generation !== since) throw new ReloadPendingError();
  const result = await controller.addComment(draft.text, "comment", key, version).catch(async (error: unknown) => {
    if (errorCode(error) !== "conflict" || errorReason(error) !== "version_mismatch") throw error;
    draft.key.settle(key);
    const fresh = await controller.repull();
    throw new Error(fresh && !matches(fresh) ? questionChanged : itemChanged);
  });
  draft.key.settle(key);
  return result;
}
