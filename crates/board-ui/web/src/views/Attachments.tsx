// Attachments in the item panel (phase 13, manifest feature `attachments`):
// the Attachments section (list, upload by picker and drop, download,
// remove; loaded lazily from `AttachmentsSection.tsx`), the chips under a
// comment, the comment form's attach control, and the preview a click on
// any of them opens (`AttachmentPreview.tsx`, lazy). Every
// byte goes through an authenticated `fetch` (the bearer header, never a
// token in a URL) and an object URL: a download through a temporary
// `<a download>`, an image preview as an `<img>` from a `blob:` URL. Object
// URLs are revoked right after the download starts and when a preview
// unmounts. Names are agent-written: text only.
import { createSignal, For, Show, type Accessor, type JSX } from "solid-js";
import { attachmentPath, type Attachment } from "../api/types";
import { attachmentErrorText, formatBytes, uploadSummary } from "../store/attachments";
import type { ItemController, UploadOutcome } from "../store/itemController";
import { PaperclipIcon } from "./Card";
import { lazyPanel } from "./lazy";
import { redactText } from "../safeLinks";
import "./panelStyles";
import { CloseIcon } from "../ui/icons";
import { Button } from "../ui/Button";

/** Files a comment can carry (`ATTACHMENTS_PER_COMMENT`). */
export const MAX_COMMENT_FILES = 20;

/** Whether a drag carries files (not text or a card). */
export function dragHasFiles(e: DragEvent): boolean {
  return e.dataTransfer?.types.includes("Files") ?? false;
}

/** What the section and the comment form need from the panel. */
export interface AttachmentsEnv {
  controller: ItemController;
  paths?: boolean;
  track: () => void;
  now: Accessor<number>;
  self: string | null;
  /** Whether the signed-in agent is a board admin (`board.roles`): an admin may remove any attachment. */
  admin: () => boolean;
  /** Shows (or, with null, clears) the panel's notice. */
  setNotice: (text: string | null) => void;
  /**
   * Reports a failure the panel words itself (the join prompt for a
   * non-member, the app's handling of 401 and 403); returns whether it did.
   */
  handled: (error: unknown) => boolean;
  /** Opens the preview of `attachment` from the clicked control. */
  preview: (attachment: Attachment, opener?: HTMLElement) => void;
  dismissPreview: () => boolean;
  clearSearch?: () => boolean;
}

/** Shows an upload's outcome: nothing when every file attached. */
export function reportUpload(env: AttachmentsEnv, outcome: UploadOutcome, prefix = ""): void {
  if (outcome.discarded !== undefined) {
    const kept = outcome.attached.length ? `Attached ${outcome.attached.map((a) => a.name).join(", ")}.` : "";
    const tail = outcome.discarded ? `${outcome.discarded} may still have been saved.` : kept ? "Discarded the rest." : "";
    return kept || tail ? env.setNotice(`${prefix}${kept}${kept && tail ? " " : ""}${tail}`) : undefined;
  }
  const first = outcome.failed[0];
  if (first === undefined) return;
  // A refusal the panel words itself (not a member, signed out) says it once.
  if (outcome.attached.length === 0 && env.handled(first.error)) return;
  env.setNotice(`${prefix}${uploadSummary(outcome)}`);
}

export async function uploadFiles(env: AttachmentsEnv, files: Iterable<File>, comment?: string): Promise<void> {
  const prefix = comment === undefined ? "" : "Posted the comment. ";
  try {
    const uploads = Array.from(files, file => ({ name: file.name, blob: file }));
    reportUpload(env, await env.controller.uploadAttachments(uploads, comment), prefix);
  } catch (error) {
    if (!env.handled(error)) env.setNotice(`${prefix}Could not attach the files: ${error instanceof Error ? error.message : "error"}`);
  }
}

export function reportFileError(env: AttachmentsEnv, action: string, error: unknown, name?: string): void {
  if (!env.handled(error)) env.setNotice(redactText(`Could not ${action}: ${attachmentErrorText(error, name)}`));
}

/** Downloads an attachment to a file, reporting a failure on the panel. */
export function download(env: AttachmentsEnv, attachment: Attachment, busy: (value: boolean) => void): void {
  busy(true);
  let headers: Headers | undefined;
  Promise.all([
    env.controller.downloadAttachment(attachment.id, undefined, response => {
      headers = response.headers;
      return response.blob();
    }),
    import("./attachmentName"),
  ]).then(
    ([blob, { saveBlob }]) => {
      busy(false);
      if (!env.controller.isDisposed) saveBlob(blob, headers);
    },
    (error: unknown) => {
      busy(false);
      if (!env.controller.isDisposed) reportFileError(env, `download ${attachment.name}`, error);
    },
  );
}

/**
 * The panel's Attachments section, loaded the first time an item panel shows
 * it (a placeholder meanwhile, Retry on a failed load).
 */
export const AttachmentsSection = lazyPanel(() => import("./AttachmentsSection").then((m) => m.default), "the attachments");

/** The attachment preview, loaded the first time one opens. */
export const AttachmentPreview = lazyPanel(() => import("./AttachmentPreview").then((m) => m.default), "the preview");

/** A comment's attachments as chips; a click opens one file in the preview tabs. */
export function AttachmentChips(p: { env: AttachmentsEnv; comment: string }): JSX.Element {
  const list = (): readonly Attachment[] => {
    p.env.track();
    return p.env.controller.store.attachments.forComment(p.comment);
  };
  return (
    <Show when={list().length > 0}>
      <div class="attachment-chips" data-testid="comment-attachments">
        <For each={list()}>
          {(a) => {
            const path = attachmentPath(a, p.env.paths) ?? a.name;
            return (
              <button type="button" class="file-chip attachment-chip" data-testid="attachment-chip" data-id={a.id} title={redactText(`Open ${path} (${formatBytes(a.size)})`)} onClick={(event) => p.env.preview(a, event.currentTarget)}>
                <PaperclipIcon />
                <span class="file-chip-name">{redactText(path)}</span>
                <span class="muted">{formatBytes(a.size)}</span>
              </button>
            );
          }}
        </For>
      </div>
    </Show>
  );
}

/** The comment form's attach control: a picker and the chosen files (sent after the comment posts). */
/**
 * Adds files to a comment's pending attachments (the picker, a paste or a drop into the
 * editor), at most `MAX_COMMENT_FILES`; past that, a notice says so. The size and the board's
 * quota are checked by the upload, which names any file that did not attach.
 */
export function addCommentFiles(current: readonly File[], chosen: readonly File[], setFiles: (files: File[]) => void, setNotice: (text: string | null) => void): void {
  const all = [...current, ...chosen];
  if (all.length > MAX_COMMENT_FILES) setNotice(`A comment can carry at most ${MAX_COMMENT_FILES} attachments.`);
  setFiles(all.slice(0, MAX_COMMENT_FILES));
}

export function CommentFiles(p: { files: Accessor<File[]>; setFiles: (files: File[]) => void; disabled: () => boolean; setNotice: (text: string | null) => void }): JSX.Element {
  let input: HTMLInputElement | undefined;
  const add = (chosen: File[]): void => addCommentFiles(p.files(), chosen, p.setFiles, p.setNotice);
  return (
    <>
      <input
        ref={input}
        type="file"
        multiple
        hidden
        data-testid="comment-attach-input"
        onChange={(e) => {
          const chosen = Array.from(e.currentTarget.files ?? []);
          e.currentTarget.value = "";
          add(chosen);
        }}
      />
      <Button size="sm" class="attach-button" testid="comment-attach" aria-label="Attach files to the comment" disabled={p.disabled()} onClick={() => input?.click()}>
        <PaperclipIcon /> Attach
      </Button>
      <Show when={p.files().length > 0}>
        <span class="attachment-chips pending-files" data-testid="comment-files">
          <For each={p.files()}>
            {(file, index) => (
              <span class="file-chip" data-testid="comment-file">
                <span class="file-chip-name">{redactText(file.name)}</span>
                <span class="muted">{formatBytes(file.size)}</span>
                <button
                  type="button"
                  class="chip-x"
                  aria-label={redactText(`Do not attach ${file.name}`)}
                  onClick={() => p.setFiles(p.files().filter((_, i) => i !== index()))}
                >
                  <CloseIcon />
                </button>
              </span>
            )}
          </For>
        </span>
      </Show>
    </>
  );
}
