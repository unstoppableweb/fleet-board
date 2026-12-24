import { errorCode, errorReason } from "../api/client";
import type { CommentWritten, ItemCard, WaitEntry } from "../api/types";
import { DraftKey } from "../draftKey";
import { ReloadPendingError, type ItemController } from "./itemController";
import { forRecipient } from "./selectedWait";

const questionChanged = "The question changed. Read the new question first.";
const itemChanged = "The item changed. Check it, then send again.";
const needsVersionCheck = "This reply needs a daemon that checks the item version. Use the comment box.";

export function waitIdentity(card: ItemCard | WaitEntry | null | undefined): string {
  if (card && "since" in card) return `${card.wait_id}:${card.since}`;
  return card?.wait_id ? `${card.wait_id}:${card.waiting_since}` : [card?.waiting_on?.id, card?.waiting_by?.id, card?.waiting_since, card?.waiting_question].join("\n");
}

export async function askQuestion(controller: ItemController, agent: string, question: string, expected?: string, multi?: { self: string; redirect?: string }) {
  const card = controller.store.card;
  const target = card?.waits?.find((wait) => wait.agent.id === agent);
  const wait = multi ? target && waitIdentity(target) : card?.wait_id;
  if (multi?.redirect) {
    const own = card?.waits?.filter((entry) => entry.asker?.id === multi.self);
    if (target || own?.length !== 1 || waitIdentity(own[0]) !== multi.redirect) throw new Error("Cannot redirect. Check the question and recipient.");
  } else if (multi && target && target.asker?.id !== multi.self) throw new Error("Someone else already asked this person.");
  else if (wait && wait !== expected) return wait;
  else if (multi && expected && !wait) throw new Error(questionChanged);
  return controller.setWaiting(agent, question, multi ? (multi.redirect ? true : undefined) : !!wait);
}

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
  const preflight = async () => {
    const read = await controller.repull(true);
    if (!read || controller.timeline !== timeline) throw new ReloadPendingError();
    return read;
  };
  const newer = (version: number): boolean => (controller.store.card?.version ?? version) > version;
  let read = await preflight();
  if (newer(read.version)) read = await preflight();
  const matches = (item: ItemCard): boolean => {
    const card = forRecipient(item, agent ?? "");
    return card.waiting_on?.id === agent && !card.question_count && !card.waiting_questions?.length && waitIdentity(card) === draft.wait;
  };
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
  const wait = features.includes("wait.multi") ? forRecipient(read, agent ?? "").wait_id : undefined;
  const result = await controller.addComment(draft.text, "comment", key, version, wait).catch(async (error: unknown) => {
    if (errorCode(error) !== "conflict" || !(errorReason(error) === "version_mismatch" || (wait && errorReason(error) === "wait_cleared"))) throw error;
    draft.key.settle(key);
    const fresh = await controller.repull();
    throw new Error(fresh && !matches(fresh) ? questionChanged : itemChanged);
  });
  draft.key.settle(key);
  return result;
}
