import { errorCode, errorReason } from "../api/client";
import type { CommentWritten, ItemCard } from "../api/types";
import { DraftKey } from "../draftKey";
import { notifyDraftsChanged } from "../navGuard";
import { ReloadPendingError, type ItemController, type UploadOutcome } from "./itemController";

const questionChanged = "The question changed. Read the new question first.";
const itemChanged = "The item changed. Check it, then send again.";

export const waitIdentity = (card: ItemCard | null | undefined): string =>
  [card?.wait_id, card?.waiting_on?.id, card?.waiting_by?.id, card?.waiting_since, card?.waiting_question].map((part) => part ?? "").join("\n");

interface ReplyAttempt {
  key: string;
  params: { item: string; body: string; kind: "comment"; if_version: number };
  files: readonly File[];
}

interface ReplyRow {
  files: File[];
  sent?: ReplyAttempt;
}

interface ReplyResult {
  result: CommentWritten;
  upload?: UploadOutcome;
}

class QuickReplies {
  private readonly byWait = new Map<string, ReplyRow>();
  readonly rows: ReadonlyMap<string, ReplyRow> = this.byWait;

  constructor(private readonly controller: ItemController, private readonly keys: DraftKey) {}

  setFiles(wait: string, files: File[]): void {
    if (this.byWait.get(wait)?.sent !== undefined) return;
    if (files.length === 0) this.byWait.delete(wait);
    else this.byWait.set(wait, { files });
    this.changed();
  }

  remove(wait: string): void {
    const row = this.byWait.get(wait);
    if (row?.sent !== undefined) this.keys.settle(row.sent.key);
    if (this.byWait.delete(wait)) this.changed();
  }

  async send(draft: { text: string; wait: string }, agent: string | null): Promise<ReplyResult> {
    const timeline = this.controller.timeline;
    if (!(await this.controller.repull()) || this.controller.timeline !== timeline) throw new ReloadPendingError();
    const card = this.controller.store.card;
    if (card === null || agent === null || card.waiting_on?.id !== agent || waitIdentity(card) !== draft.wait) throw new Error(questionChanged);
    const row = this.byWait.get(draft.wait);
    if (row?.sent !== undefined) throw new Error(itemChanged);
    const files = row?.files ?? [];
    const sent: ReplyAttempt = {
      key: this.keys.for(`${draft.wait}\n${draft.text}`),
      params: { item: card.id, body: draft.text, kind: "comment", if_version: card.version },
      files: [...files],
    };
    this.byWait.set(draft.wait, { files, sent });
    this.changed();
    return this.retry(draft.wait);
  }

  async retry(wait: string): Promise<ReplyResult> {
    const row = this.byWait.get(wait);
    const sent = row?.sent;
    if (row === undefined || sent === undefined) throw new Error(itemChanged);
    const { params, key, files } = sent;
    if (this.controller.store.id !== params.item) throw new ReloadPendingError();
    let result: CommentWritten;
    try {
      result = await this.controller.addComment(params.body, params.kind, key, params.if_version);
    } catch (error) {
      if (errorCode(error) !== "conflict" || errorReason(error) !== "version_mismatch") throw error;
      this.keys.settle(key);
      this.byWait.delete(wait);
      this.setFiles(wait, row.files);
      const refreshed = await this.controller.repull();
      throw new Error(refreshed && waitIdentity(this.controller.store.card) !== wait ? questionChanged : itemChanged);
    }
    const upload = files.length === 0 ? undefined : (
      this.controller.store.id === params.item
        ? this.controller.uploadAttachments(files.map((file) => ({ name: file.name, blob: file })), result.comment.id)
        : Promise.reject(new ReloadPendingError())
    ).catch((error: unknown) => ({ attached: [], failed: files.map((file) => ({ name: file.name, error })) }));
    this.remove(wait);
    return { result, upload: await upload };
  }

  private changed(): void {
    this.controller.store.touch();
    notifyDraftsChanged();
  }
}

const panels = new WeakMap<ItemController, QuickReplies>();

export function quickReplies(controller: ItemController, keys?: DraftKey): QuickReplies {
  let replies = panels.get(controller);
  if (replies === undefined) panels.set(controller, (replies = new QuickReplies(controller, keys ?? new DraftKey())));
  return replies;
}
