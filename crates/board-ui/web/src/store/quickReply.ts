import { errorCode, errorReason } from "../api/client";
import type { ItemCard } from "../api/types";
import { DraftKey } from "../draftKey";
import { ReloadPendingError, type ItemController, type UploadOutcome } from "./itemController";

const questionChanged = "The question changed. Read the new question first.";
const itemChanged = "The item changed. Check it, then send again.";

export const waitIdentity = (card: ItemCard | null | undefined): string =>
  [card?.wait_id, card?.waiting_on?.id, card?.waiting_by?.id, card?.waiting_since, card?.waiting_question].map((part) => part ?? "").join("\n");

export interface ReplyDraft {
  wait: string;
  text: string;
  files: File[];
  key: DraftKey;
}

export function editReplyDraft(drafts: readonly ReplyDraft[], wait: string, patch: Partial<Pick<ReplyDraft, "text" | "files">>): ReplyDraft {
  return { ...(drafts.find((draft) => draft.wait === wait) ?? { wait, text: "", files: [], key: new DraftKey() }), ...patch };
}

export async function sendQuickReply(controller: ItemController, draft: ReplyDraft, agent: string | null): Promise<{ upload?: Promise<UploadOutcome> }> {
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
  const key = draft.key.for(draft.text);
  const result = await controller.addComment(draft.text, "comment", key, read.version).catch(async (error: unknown) => {
    draft.key.settle(key);
    if (errorCode(error) !== "conflict" || errorReason(error) !== "version_mismatch") throw error;
    const fresh = await controller.repull();
    throw new Error(fresh && !matches(fresh) ? questionChanged : itemChanged);
  });
  draft.key.settle(key);
  if (draft.files.length === 0) return {};
  const upload = controller.store.id === read.id && controller.timeline === timeline
    ? controller.uploadAttachments(draft.files.map((file) => ({ name: file.name, blob: file })), result.comment.id)
    : Promise.reject(new ReloadPendingError());
  return { upload: upload.catch((error: unknown) => ({ attached: [], failed: draft.files.map((file) => ({ name: file.name, error })) })) };
}
