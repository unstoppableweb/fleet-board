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

export function quickReplyReadOnly(frozen: boolean, sending: boolean, posted: boolean, earlier: boolean): boolean {
  return frozen || sending || posted || earlier;
}

export async function sendQuickReply(controller: ItemController, draft: ReplyDraft, agent: string | null, features: readonly string[] | undefined): Promise<CommentWritten> {
  if (!features?.includes("comment.if_version")) throw new Error(needsVersionCheck);
  const timeline = controller.timeline;
  const preflight = async () => {
    const read = await controller.repull();
    if (!read || controller.timeline !== timeline) throw new ReloadPendingError();
    return read;
  };
  const newer = (version: number): boolean => (controller.store.card?.version ?? version) > version;
  let read = await preflight();
  if (newer(read.version)) read = await preflight();
  const matches = (card: ItemCard): boolean => agent !== null && card.waiting_on?.id === agent && !card.waiting_questions?.length && waitIdentity(card) === draft.wait;
  const sameWait = matches(read);
  if (!sameWait || newer(read.version)) {
    draft.key.settle();
    throw new Error(sameWait ? itemChanged : questionChanged);
  }
  const { key, params: version } = draft.key.sent(draft.text, read.version);
  const result = await controller.addComment(draft.text, "comment", key, version).catch(async (error: unknown) => {
    if (errorCode(error) !== "conflict" || errorReason(error) !== "version_mismatch") throw error;
    draft.key.settle(key);
    const fresh = await controller.repull();
    throw new Error(fresh && !matches(fresh) ? questionChanged : itemChanged);
  });
  draft.key.settle(key);
  return result;
}
