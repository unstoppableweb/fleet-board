// The item panel's Attachments section (phase 13): the list, upload by
// picker or drop, download and removal; a name opens the preview
// (`AttachmentPreview.tsx`). It is a lazy chunk (`lazyPanel` in
// `Attachments.tsx`, docs/agents/web.md "Bundle budget"): most sessions never
// open an item with files, so its code stays out of the item panel's chunk.
// The card count is in the entry; the comment chips and the comment form's
// attach control are the panel's. Every byte goes through an authenticated `fetch` and an object URL
// (see `Attachments.tsx`); names are agent-written: text only.
import { createMemo, createSignal, For, onCleanup, onMount, Show, type Accessor, type JSX } from "solid-js";
import { attachmentPath, type Attachment } from "../api/types";
import { attachmentErrorText, canRemoveAttachment, formatBytes } from "../store/attachments";
import type { UploadFile } from "../store/itemController";
import { download, dragHasFiles, reportUpload, toUploads, type AttachmentsEnv } from "./Attachments";
import { ago } from "./Inbox";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import "./panelStyles";
import { CloseIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";

const AttachmentTree = lazyPanel(() => import("./files/AttachmentTree").then(module => module.default), "the attachment list");

/** One attachment in the section: name (download), size, type, uploader, time; preview and remove. */
function AttachmentRow(p: { env: AttachmentsEnv; attachment: Attachment; frozen: () => boolean; removing: Accessor<string | null>; remove: (a: Attachment) => void }): JSX.Element {
  const a = p.attachment;
  const [fetching, setFetching] = createSignal(false);
  const removable = (): boolean => {
    p.env.track();
    return canRemoveAttachment(a, p.env.self, p.env.controller.store.card?.owner?.id, p.env.admin());
  };
  return (
    <div class="attachment" data-testid="attachment" data-id={a.id} data-name={redactText(a.name)} data-type={redactText(a.content_type)} data-comment={a.comment_id}>
      <div class="attachment-line">
        <button type="button" class="link-button attachment-name" data-testid="attachment-open" title={redactText(`Open ${a.name}`)} onClick={(event) => p.env.preview(a, event.currentTarget)}>
          {redactText(a.name)}
        </button>
        <span class="attachment-size" data-testid="attachment-size">
          {formatBytes(a.size)}
        </span>
        <span class="spacer" />
        <Button variant="ghost" size="sm" busy={fetching()} onClick={() => download(p.env, a, setFetching)} testid="attachment-download">
          {fetching() ? "Downloading…" : "Download"}
        </Button>
        <Show when={removable()}>
          <button
            type="button"
            class="chip-x"
            aria-label={redactText(`Remove ${a.name}`)}
            data-testid="attachment-remove"
            disabled={p.frozen() || p.removing() === a.id}
            onClick={() => p.remove(a)}
          >
            <CloseIcon />
          </button>
        </Show>
      </div>
      <div class="attachment-meta muted">
        <span class="attachment-type">{redactText(a.content_type)}</span>
        <span>{redactText(`@${a.uploader.name}`)}</span>
        <Show when={a.comment_id !== undefined}>
          <span>on a comment</span>
        </Show>
        <time dateTime={new Date(a.created_at).toISOString()}>{ago(a.created_at, p.env.now())}</time>
      </div>
    </div>
  );
}

/** The panel's Attachments section: every attachment of the item and its comments, upload by picker or drop. */
export default function AttachmentsSection(p: { env: AttachmentsEnv; frozen: () => boolean }): JSX.Element {
  const { controller, track } = p.env;
  const { attachments } = controller.store;
  const [uploading, setUploading] = createSignal(false);
  const [over, setOver] = createSignal(false);
  const [removing, setRemoving] = createSignal<string | null>(null);
  let input: HTMLInputElement | undefined;
  let lost: string | undefined;
  const row = (file: Attachment) => {
    const node = <AttachmentRow env={p.env} attachment={file} frozen={p.frozen} removing={removing} remove={remove} /> as HTMLElement;
    onCleanup(() => {
      if (node.parentElement?.contains(document.activeElement)) lost = file.id;
    });
    onMount(() => {
      if (lost !== file.id) return;
      lost = undefined;
      if (document.activeElement === document.body) node.querySelector("button")?.focus();
    });
    return node;
  };
  const count = (): number => {
    track();
    return controller.store.attachmentCount;
  };
  const list = createMemo<readonly Attachment[]>((previous) => {
    track();
    return !attachments.loaded && !attachments.size && count() ? previous : attachments.all;
  }, []);
  const more = (): boolean => {
    track();
    return attachments.loaded && !attachments.complete;
  };
  const paging = (): boolean => {
    track();
    return controller.attachmentsLoading;
  };
  const failed = (): boolean => {
    track();
    return controller.attachmentsFailed !== null;
  };
  const upload = (files: UploadFile[]): void => {
    if (files.length === 0 || uploading() || p.frozen()) return;
    p.env.setNotice(null);
    setUploading(true);
    controller.uploadAttachments(files).then(
      (outcome) => {
        setUploading(false);
        reportUpload(p.env, outcome);
      },
      (error: unknown) => {
        setUploading(false);
        if (!p.env.handled(error)) p.env.setNotice(`Could not attach the files: ${error instanceof Error ? error.message : "error"}`);
      },
    );
  };
  const remove = (a: Attachment): void => {
    if (removing() !== null) return;
    p.env.setNotice(null);
    setRemoving(a.id);
    controller.deleteAttachment(a.id).then(
      () => setRemoving(null),
      (error: unknown) => {
        setRemoving(null);
        if (!p.env.handled(error)) p.env.setNotice(redactText(`Could not remove ${a.name}: ${attachmentErrorText(error, a.name) ?? (error instanceof Error ? error.message : "error")}`));
      },
    );
  };
  const onDragOver = (e: DragEvent): void => {
    if (!dragHasFiles(e)) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = p.frozen() ? "none" : "copy";
    setOver(true);
  };
  const onDragLeave = (e: DragEvent): void => {
    const next = e.relatedTarget;
    if (next instanceof Node && (e.currentTarget as HTMLElement).contains(next)) return;
    setOver(false);
  };
  const onDrop = (e: DragEvent): void => {
    if (!dragHasFiles(e)) return;
    e.preventDefault();
    e.stopPropagation();
    setOver(false);
    upload(toUploads(e.dataTransfer?.files ?? []));
  };
  return (
    <section
      class="item-section attachments-section"
      classList={{ over: over() }}
      aria-labelledby="item-attachments-head"
      data-testid="attachments-section"
      data-count={count()}
      onDragOver={onDragOver}
      onDragEnter={onDragOver}
      onDragLeave={onDragLeave}
      onDrop={onDrop}
    >
      <div class="section-head">
        <h3 id="item-attachments-head">
          Attachments <span class="muted" data-testid="attachment-count">{count()}</span>
        </h3>
        <span class="spacer" />
        <input
          ref={input}
          type="file"
          multiple
          hidden
          data-testid="attachment-input"
          onChange={(e) => {
            const files = toUploads(e.currentTarget.files ?? []);
            e.currentTarget.value = "";
            upload(files);
          }}
        />
        <Button variant="secondary" size="sm" testid="attachment-add" disabled={uploading() || p.frozen()} onClick={() => input?.click()}>
          {uploading() ? "Uploading…" : "Attach files"}
        </Button>
      </div>
      <Show when={list().length > 0} fallback={<p class="muted attach-hint">{attachments.loaded || failed() ? "No attachments. Drop files here or use Attach files." : "Loading…"}</p>}>
        <Show when={count() > 1 || list().length > 1 || list().some(file => attachmentPath(file, p.env.paths))} fallback={
          <ul class="attachments" data-testid="attachments"><For each={list()}>{file => <li>{row(file)}</li>}</For></ul>
        }>
          <AttachmentTree env={p.env} files={list()} row={row} />
        </Show>
      </Show>
      <Show
        when={failed()}
        fallback={
          <Show when={more()}>
            <Button variant="secondary" size="sm" class="more" testid="attachments-more" disabled={paging() || p.frozen()} onClick={() => void controller.loadMoreAttachments()}>
              {paging() ? "Loading…" : "More attachments"}
            </Button>
          </Show>
        }
      >
        <p class="notice error page-error" role="alert" data-testid="attachments-error">
          <span>Could not load the attachments.</span>
          <Button variant="secondary" size="sm" testid="attachments-error-retry" disabled={paging() || p.frozen()} onClick={() => void controller.loadMoreAttachments()}>
            {paging() ? "Loading…" : "Retry"}
          </Button>
        </p>
      </Show>
    </section>
  );
}
