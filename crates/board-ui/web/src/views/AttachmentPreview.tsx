// The attachment preview: a lightbox over the item panel,
// loaded lazily the first time an attachment opens (`Attachments.tsx`), so
// the first load never pays for it. Markdown renders through the same
// sanitising renderer as descriptions and comments (DOM nodes, never HTML);
// JSON is pretty-printed and text shown in monospace, both as text nodes;
// rasters show inline from a `blob:` URL; anything else offers the
// download. Text reads at most TEXT_PREVIEW_MAX bytes (the stream is
// cancelled there) with "Show all" up to SHOW_ALL_MAX. Every byte comes
// through the authenticated fetch; the kind is judged by the stored type
// and the response's, never the name.
//
// Keyboard (DESIGN.md, "Keyboard"): Esc closes the preview only, and focus
// returns to what opened it; ← and → step through the group (a comment's
// files, or the section's list); Tab stays inside.
import { createEffect, createSignal, For, on, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import type { Attachment } from "../api/types";
import { imageBudgetProblem, imageInfo } from "../store/imageInfo";
import { formatBytes, prettyJson, previewKind, SHOW_ALL_MAX, stepAttachment, TEXT_PREVIEW_MAX, type PreviewKind } from "../store/attachments";
import { Button, IconButton } from "../ui/Button";
import { ChevronLeftIcon, ChevronRightIcon, CloseIcon } from "../ui/icons";
import { uid } from "../ui/ids";
import { isTypingTarget } from "../ui/shortcuts";
import { download, type AttachmentsEnv } from "./Attachments";
import { Markdown } from "./Markdown";
import { PREVIEW_OVERREAD, redactShown, withheldTail } from "./previewCut";
import { redactText } from "../safeLinks";
import "./panelStyles";
import "../styles/attachment-preview.css";
import { writeClipboard } from "../egress";

type Loaded =
  | { state: "loading" }
  | { state: "failed"; why: string; detail?: string }
  | { state: "image"; url: string }
  | { state: "text"; text: string; whole: boolean };

/** One attachment's bytes, read for its kind; a new attachment (or "Show all") reads again. */
function load(env: AttachmentsEnv, attachment: Attachment, kind: PreviewKind, whole: boolean, done: (loaded: Loaded) => void): () => void {
  const abort = new AbortController();
  let url: string | null = null;
  let alive = true;
  if (kind === "none") done({ state: "failed", why: "none" });
  else {
    const cap = kind === "image" || whole ? undefined : TEXT_PREVIEW_MAX + PREVIEW_OVERREAD;
    env.controller.downloadAttachment(attachment.id, abort.signal, cap).then(
      async (blob) => {
        if (!alive) return;
        // The stored type chose the kind; the response must agree (never SVG or HTML).
        if (previewKind(blob.type || attachment.content_type) !== kind) return done({ state: "failed", why: "type" });
        if (kind === "image") {
          // Checked from its header first: a small file can claim gigabytes of decoded pixels or frames.
          const problem = imageBudgetProblem(imageInfo(new Uint8Array(await blob.arrayBuffer())));
          if (!alive) return;
          if (problem !== null) return done({ state: "failed", why: "image", detail: problem });
          url = URL.createObjectURL(blob);
          return done({ state: "image", url });
        }
        const text = await blob.text();
        const entire = whole || attachment.size <= TEXT_PREVIEW_MAX + PREVIEW_OVERREAD;
        // The read as fetched: its cut is made when it is shown, so a table that loads later reads it again.
        if (alive) done({ state: "text", text, whole: entire });
      },
      () => {
        if (alive) done({ state: "failed", why: "fetch" });
      },
    );
  }
  return () => {
    alive = false;
    abort.abort();
    if (url !== null) URL.revokeObjectURL(url);
  };
}

/** Adds a Copy button to each code block of a rendered markdown body. */
function addCopyButtons(root: HTMLElement): void {
  for (const pre of root.querySelectorAll("pre")) {
    if (pre.querySelector(".md-copy")) continue;
    // The shared Button's look (ghost, small), built as plain DOM inside the rendered markdown.
    const button = document.createElement("button");
    button.type = "button";
    button.className = "ui-button md-copy";
    button.dataset.variant = "ghost";
    button.dataset.size = "sm";
    button.textContent = "Copy";
    button.setAttribute("aria-label", "Copy the code");
    button.addEventListener("click", () => {
      const code = pre.querySelector("code")?.textContent ?? "";
      writeClipboard(code).then(
        () => (button.textContent = "Copied"),
        () => (button.textContent = "Select to copy"),
      );
    });
    pre.prepend(button);
  }
}

function Body(p: { env: AttachmentsEnv; attachment: Attachment; raw: Accessor<boolean>; zoom: Accessor<boolean>; setZoom: (value: boolean) => void }): JSX.Element {
  const kind = previewKind(p.attachment.content_type);
  const [loaded, setLoaded] = createSignal<Loaded>({ state: "loading" });
  const [whole, setWhole] = createSignal(false);
  createEffect(
    on(whole, (all) => {
      setLoaded({ state: "loading" });
      onCleanup(load(p.env, p.attachment, kind, all, setLoaded));
    }),
  );
  let markdown: HTMLDivElement | undefined;
  createEffect(() => {
    const value = loaded();
    if (value.state === "text" && kind === "markdown" && !p.raw() && markdown) queueMicrotask(() => markdown && addCopyButtons(markdown));
  });
  const text = (): string => {
    const value = loaded();
    if (value.state !== "text") return "";
    // Shown as text (raw Markdown or JSON, plain text): a sign-in link to this
    // daemon shows no token here either. Both readings, as the daemon reads
    // all text: a body that inline marks split is hidden here too.
    const read = value.whole ? value.text : withheldTail(value.text, kind);
    return redactShown(kind === "json" && !p.raw() ? prettyJson(read, value.whole) : read, value.whole);
  };
  const cut = (): boolean => {
    const value = loaded();
    return value.state === "text" && !value.whole;
  };
  const failure = ({ why, detail }: { why: string; detail?: string }): string =>
    why === "image" ? `The image isn't previewed here. ${detail ?? ""}` : why === "none" ? `There is no preview for ${p.attachment.content_type}.` : why === "type" ? "The file's type changed; it can't be previewed." : "Could not load the preview.";
  return (
    // Focusable and named so a keyboard user can scroll it (PageDown, arrows, Space) and a screen reader announces it.
    <div class="preview-body" data-testid="preview-body" data-kind={kind} tabIndex={0} role="region" aria-label={redactText(`Contents of ${p.attachment.name}`)}>
      <Show when={loaded().state === "loading"}>
        <p class="muted" role="status">
          Loading preview…
        </p>
      </Show>
      <Show when={(() => { const v = loaded(); return v.state === "failed" ? v : null; })()}>
        {(why) => (
          <div class="preview-empty" data-testid="preview-unavailable">
            <p>{failure(why())}</p>
            <Button variant="primary" onClick={() => download(p.env, p.attachment, () => undefined)} testid="preview-download-fallback">
              {redactText(`Download ${p.attachment.name}`)}
            </Button>
          </div>
        )}
      </Show>
      <Show when={(() => { const v = loaded(); return v.state === "image" ? v.url : null; })()}>
        {(url) => (
          // The header's Fit / Full size button is the keyboard control; a click on the image toggles it too.
          <div class="preview-image" data-zoom={p.zoom() ? "actual" : "fit"}>
            <img src={url()} alt={redactText(p.attachment.name)} data-testid="preview-image" onClick={() => p.setZoom(!p.zoom())} />
          </div>
        )}
      </Show>
      <Show when={loaded().state === "text"}>
        <Show when={cut()}>
          <p class="preview-cut" data-testid="preview-cut">
            Showing the first {formatBytes(TEXT_PREVIEW_MAX)} of {formatBytes(p.attachment.size)}.{" "}
            <Show when={p.attachment.size <= SHOW_ALL_MAX} fallback={<>Download it for the rest.</>}>
              <Button variant="link" onClick={() => setWhole(true)} testid="preview-show-all">
                Show all
              </Button>
            </Show>
          </p>
        </Show>
        <Show when={kind === "markdown" && !p.raw()} fallback={<pre class="preview-text" data-testid="preview-text">{text()}</pre>}>
          <div ref={markdown}>
            <Markdown text={text()} class="preview-markdown" testid="preview-markdown" />
          </div>
        </Show>
      </Show>
    </div>
  );
}

export interface AttachmentPreviewProps {
  env: AttachmentsEnv;
  /** The attachment shown; a step replaces it. */
  attachment: Attachment;
  /** What ← and → step through. */
  group: readonly Attachment[];
  step: (to: Attachment) => void;
  close: () => void;
}

export default function AttachmentPreview(p: AttachmentPreviewProps): JSX.Element {
  const titleId = uid("preview-title");
  const opener = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
  const [raw, setRaw] = createSignal(false);
  const [zoom, setZoom] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [copied, setCopied] = createSignal<string | null>(null);
  let box: HTMLDivElement | undefined;
  let closeButton: HTMLButtonElement | undefined;
  queueMicrotask(() => closeButton?.focus());
  // Keys go to the preview wherever focus is (a control that a step removes
  // drops focus to the page): a capture listener, before the panel's own.
  const keys = (e: KeyboardEvent): void => onKeyDown(e);
  document.addEventListener("keydown", keys, true);
  onCleanup(() => {
    document.removeEventListener("keydown", keys, true);
    opener?.focus();
  });
  // A step shows the next file afresh: its own raw state and status.
  createEffect(
    on(
      () => p.attachment.id,
      () => {
        setRaw(false);
        setZoom(false);
        setCopied(null);
      },
      { defer: true },
    ),
  );
  const kind = (): PreviewKind => previewKind(p.attachment.content_type);
  const position = (): string => {
    const at = p.group.findIndex((a) => a.id === p.attachment.id);
    return at < 0 || p.group.length < 2 ? "" : `${at + 1} of ${p.group.length}`;
  };
  const go = (delta: 1 | -1): void => {
    const next = stepAttachment(p.group, p.attachment.id, delta);
    if (next) p.step(next);
  };
  const copyLink = (): void => {
    // Redacted (gate G3): a crafted address's search or route never reaches the clipboard.
    writeClipboard(redactText(location.href)).then(
      () => setCopied("Link copied."),
      () => setCopied("Copy the address from the address bar."),
    );
  };
  const onKeyDown = (e: KeyboardEvent): void => {
    if (e.key === "Escape") {
      // The preview only: never the panel under it.
      e.preventDefault();
      e.stopImmediatePropagation();
      p.close();
      return;
    }
    if ((e.key === "ArrowLeft" || e.key === "ArrowRight") && !e.altKey && !e.ctrlKey && !e.metaKey && !isTypingTarget(e.target)) {
      e.preventDefault();
      e.stopImmediatePropagation();
      go(e.key === "ArrowRight" ? 1 : -1);
      return;
    }
    // The preview is modal: no single-key shortcut reaches the board under it
    // (focus can drop to the page). Enter and Space still press the focused control.
    if (e.key.length === 1 && !e.altKey && !e.ctrlKey && !e.metaKey) e.stopImmediatePropagation();
    if (e.key !== "Tab" || box === undefined) return;
    const focusable = [...box.querySelectorAll<HTMLElement>('button:not([disabled]), a[href], [tabindex="0"]')];
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    if (first === undefined || last === undefined) return;
    // Focus outside the preview (dropped to the page) comes back in.
    if (!box.contains(document.activeElement)) {
      e.preventDefault();
      (e.shiftKey ? last : first).focus();
    } else if (e.shiftKey && document.activeElement === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && document.activeElement === last) {
      e.preventDefault();
      first.focus();
    }
  };
  return (
    <Portal>
      <div class="preview-scrim" data-testid="preview-scrim" onClick={() => p.close()} />
      <div ref={box} class="preview" role="dialog" aria-modal="true" aria-labelledby={titleId} data-testid="attachment-preview-dialog" data-id={p.attachment.id} data-kind={kind()} tabIndex={-1}>
        <header class="preview-head">
          <div class="preview-heading">
            <h2 class="preview-title" id={titleId} data-testid="preview-title" title={redactText(p.attachment.name)}>
              {redactText(p.attachment.name)}
            </h2>
            <p class="preview-meta">
              {formatBytes(p.attachment.size)} · {p.attachment.content_type} · {redactText(`@${p.attachment.uploader.name}`)}
              <Show when={position()}>{(at) => <> · {at()}</>}</Show>
            </p>
          </div>
          <div class="preview-actions">
            <Show when={p.group.length > 1}>
              <IconButton label="Previous file" icon={ChevronLeftIcon} shortcut="ArrowLeft" variant="ghost" size="sm" onClick={() => go(-1)} testid="preview-prev" />
              <IconButton label="Next file" icon={ChevronRightIcon} shortcut="ArrowRight" variant="ghost" size="sm" onClick={() => go(1)} testid="preview-next" />
            </Show>
            <Show when={kind() === "image"}>
              <Button variant="ghost" size="sm" onClick={() => setZoom(!zoom())} testid="preview-zoom">
                {zoom() ? "Fit" : "Full size"}
              </Button>
            </Show>
            <Show when={kind() === "markdown" || kind() === "json"}>
              <Button variant="ghost" size="sm" onClick={() => setRaw(!raw())} testid="preview-raw">
                {raw() ? "Rendered" : "View raw"}
              </Button>
            </Show>
            <Button variant="ghost" size="sm" onClick={copyLink} testid="preview-copy-link">
              Copy link
            </Button>
            <Button variant="secondary" size="sm" busy={busy()} onClick={() => download(p.env, p.attachment, setBusy)} testid="preview-download">
              {busy() ? "Downloading…" : "Download"}
            </Button>
            <IconButton label="Close" icon={CloseIcon} shortcut="Escape" variant="ghost" size="sm" ref={(el) => (closeButton = el)} onClick={() => p.close()} testid="preview-close" />
          </div>
        </header>
        <Show when={copied()}>
          <p class="preview-status muted" role="status" data-testid="preview-status">
            {copied()}
          </p>
        </Show>
        <For each={[p.attachment]}>{(attachment) => <Body env={p.env} attachment={attachment} raw={raw} zoom={zoom} setZoom={setZoom} />}</For>
      </div>
    </Portal>
  );
}
