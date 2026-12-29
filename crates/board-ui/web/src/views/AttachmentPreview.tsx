// The attachment preview beside the item,
// loaded lazily the first time an attachment opens (`Attachments.tsx`), so
// the first load never pays for it. Markdown renders through the same
// sanitising renderer as descriptions and comments (DOM nodes, never HTML);
// JSON is pretty-printed and text shown in monospace, both as text nodes;
// rasters show inline from a `blob:` URL; anything else offers the
// download. Text reads at most TEXT_PREVIEW_MAX bytes (the stream is
// cancelled there) with "Show all" up to SHOW_ALL_MAX. Every byte comes
// through the authenticated fetch; the kind is judged by the stored type
// and the response's, never the name.
import { createEffect, createMemo, createSignal, For, on, onCleanup, onMount, Show, type JSX, type Signal } from "solid-js";
import type { Attachment } from "../api/types";
import { imageBudgetProblem, imageInfo } from "../store/imageInfo";
import { modalOpen } from "../search/viewSearch";
import { prettyJson, previewKind, SHOW_ALL_MAX, stepAttachment, TEXT_PREVIEW_MAX, type PreviewKind } from "../store/attachmentPreview";
import { formatBytes } from "../store/attachments";
import { Button, IconButton } from "../ui/Button";
import { CloseIcon, InfoIcon } from "../ui/icons";
import { LinkIcon } from "../ui/panelIcons";
import { Tooltip } from "../ui/Tooltip";
import { Popover } from "../ui/Popover";
import { uid } from "../ui/ids";
import { Divider } from "./Divider";
import { lazyPanel } from "./lazy";
import { previewTabs, type PreviewProps, type PreviewTab } from "./previewTabs";
import { DownloadIcon, FitIcon, FullIcon, RawIcon, RenderIcon } from "./previewIcons";
import { download, type AttachmentsEnv } from "./Attachments";
import { Markdown } from "./Markdown";
import { PREVIEW_OVERREAD, redactShown, withheldTail } from "./previewCut";
import { essence, looksLikeReport, readReport, reportLimit, showReport, type ReportState } from "./report";
import { redactText } from "../safeLinks";
import "./panelStyles";
import "../styles/attachment-preview.css";
import { writeClipboard } from "../egress";

const CsvPreview = lazyPanel(() => import("./CsvPreview").then(module => module.default), "the CSV preview");

type Loaded =
  | { state: "loading" }
  | { state: "failed"; why: string; detail?: string }
  | { state: "image"; url: string }
  | { state: "report"; source: string }
  | { state: "text"; text: string; whole: boolean; csv?: boolean };

/**
 * At most the first `maxBytes` of a response body, typed like the response:
 * reading stops, and the rest of the stream is cancelled, once that many
 * bytes have arrived, so a preview never fetches a whole large file.
 */
async function readHead(response: Response, maxBytes: number): Promise<Blob> {
  if (!response.body) throw new Error("Missing attachment stream");
  const reader = response.body.getReader();
  const parts: Uint8Array[] = [];
  let read = 0;
  try {
    while (read < maxBytes) {
      const { done, value } = await reader.read();
      if (done) break;
      const part = value.byteLength > maxBytes - read ? value.subarray(0, maxBytes - read) : value;
      parts.push(part);
      read += part.byteLength;
    }
  } finally {
    void reader.cancel().catch(() => undefined);
  }
  return new Blob(parts as BlobPart[], { type: response.headers.get("Content-Type") ?? "" });
}

/** One attachment's bytes, read for its kind; a new attachment (or "Show all") reads again. */
function load(env: AttachmentsEnv, attachment: Attachment, kind: PreviewKind, whole: boolean, check: boolean, done: (loaded: Loaded) => void): () => void {
  const abort = new AbortController();
  let url: string | null = null;
  let alive = true;
  if (kind === "none" && !check) done({ state: "failed", why: "none" });
  else {
    const cap = check ? attachment.size + 1 : kind === "image" || whole ? undefined : TEXT_PREVIEW_MAX + PREVIEW_OVERREAD;
    env.controller.downloadAttachment(attachment.id, abort.signal, cap === undefined ? undefined : response => readHead(response, cap)).then(
      async (blob) => {
        if (!alive) return;
        const plain = essence(attachment.content_type) === "text/plain" ? await blob.text() : undefined;
        if (!alive) return;
        if (check || (plain !== undefined && looksLikeReport(plain))) {
          const report = await readReport(blob, attachment.size, attachment.content_type);
          if (!alive) return;
          if (check || report.state === "report") return done(report);
        }
        if (previewKind(blob.type || attachment.content_type) !== kind) return done({ state: "failed", why: "type" });
        if (kind === "image") {
          // Checked from its header first: a small file can claim gigabytes of decoded pixels or frames.
          const problem = imageBudgetProblem(imageInfo(new Uint8Array(await blob.arrayBuffer())));
          if (!alive) return;
          if (problem !== null) return done({ state: "failed", why: "image", detail: problem });
          url = URL.createObjectURL(blob);
          return done({ state: "image", url });
        }
        const text = plain ?? await blob.text();
        const entire = whole || attachment.size <= TEXT_PREVIEW_MAX + PREVIEW_OVERREAD;
        // The read as fetched: its cut is made when it is shown, so a table that loads later reads it again.
        const csv = entire && blob.size === attachment.size && essence(attachment.content_type) === "text/csv" && essence(blob.type) === "text/csv";
        if (alive) done({ state: "text", text, whole: entire, csv });
      },
    ).catch(() => {
      if (alive) done({ state: "failed", why: "fetch" });
    });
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

function Report(props: { tab: PreviewTab; panel: HTMLElement; source: string; fallback?: () => void }): JSX.Element {
  const [source, setSource] = props.tab.mode;
  const [state, setState] = createSignal<ReportState>(props.source ? "loading" : "blocked");
  const [retry, setRetry] = createSignal(0);
  let host!: HTMLDivElement;
  const limited = () => state() === "limit" || state() === "complex";
  createEffect(on(() => [source(), retry()] as const, ([raw]) => {
    if (!props.source) return;
    if (raw && state() === "loaded") return void setState("source");
    setState("loading");
    onCleanup(showReport(host, props.source, raw, result => {
      if (props.fallback && ["failed", "complex", "limit", "markup"].includes(result)) return props.fallback();
      setState(result === "markup" ? "blocked" : result);
    }));
  }));
  return (
    <div class="report" data-testid="report" data-state={state()}>
      <Show when={state() !== "blocked" && !limited()} fallback={<p role="status">{limited() ? "Report too complex to show." : "Report withheld."}</p>}>
        <div class="report-controls" role="group" aria-label="HTML preview">
          <strong>Isolated report</strong>
          <Button size="sm" variant={source() ? "ghost" : "secondary"} aria-label={source() ? "Rendered" : "Rendered, selected"} onClick={() => setSource(false)}>Rendered</Button>
          <Button size="sm" variant={source() ? "secondary" : "ghost"} aria-label={source() ? "Source, selected" : "Source"}
            disabled={!source() && state() !== "loaded"} onClick={() => setSource(true)}>Source</Button>
        </div>
        <Show when={!source()}>
          <span>Scripts do not run. Do not enter credentials or drop files here.</span>
        </Show>
      </Show>
      <Show when={state() === "loading"}><span role="status">Checking report…</span></Show>
      <Show when={state() === "failed"}>
        <div role="status">Could not show this report. <Button size="sm" onClick={() => { props.panel.focus(); setRetry(value => value + 1); }}>Retry</Button></div>
      </Show>
      <Show when={state() === "source" || state() === "complex" || state() === "blocked"}>
        <pre class="preview-text" data-testid="preview-text">{state() === "blocked" ? "Source redacted." : props.source}</pre>
      </Show>
      <div class="report-frame" ref={host} hidden={state() !== "loaded" && state() !== "loading"} />
    </div>
  );
}

function Body(p: { env: AttachmentsEnv; attachment: Attachment; tab: PreviewTab; id: string }): JSX.Element {
  const kind = previewKind(p.attachment.content_type);
  const tab = p.tab;
  const [mode, setMode] = tab.mode;
  let body!: HTMLDivElement;
  const resume = (): void => body.scrollTo(tab.left, tab.top);
  const [loaded, setLoaded] = createSignal<Loaded>({ state: "loading" });
  const [whole, setWhole] = createSignal(tab.whole);
  const [check, setCheck] = createSignal(false);
  const [retry, setRetry] = createSignal(0);
  const generic = essence(p.attachment.content_type) === "application/octet-stream";
  const eligible = Number.isSafeInteger(p.attachment.size) && p.attachment.size > 0 && p.attachment.size <= TEXT_PREVIEW_MAX;
  createEffect(
    on(() => [whole(), check(), retry()] as const, ([all, html]) => {
      setLoaded({ state: "loading" });
      onCleanup(load(p.env, p.attachment, kind, all, html, setLoaded));
    }),
  );
  let markdown: HTMLDivElement | undefined;
  createEffect(() => {
    const value = loaded();
    mode();
    if (value.state === "text") queueMicrotask(() => {
      if (markdown?.isConnected) addCopyButtons(markdown);
      resume();
    });
  });
  createEffect(on(mode, () => {
    tab.top = tab.left = 0;
    resume();
  }, { defer: true }));
  const text = (): string => {
    const value = loaded();
    if (value.state !== "text") return "";
    // Shown as text (raw Markdown or JSON, plain text): a sign-in link to this
    // daemon shows no token here either. Both readings, as the daemon reads
    // all text: a body that inline marks split is hidden here too.
    const read = value.whole ? value.text : withheldTail(value.text, kind);
    return redactShown(kind === "json" && !mode() ? prettyJson(read, value.whole) : read, value.whole);
  };
  const csv = () => {
    const value = loaded();
    if (value.state !== "text" || !value.csv) return;
    const shown = text();
    return { text: shown, masked: shown !== value.text };
  };
  const cut = (): boolean => {
    const value = loaded();
    return value.state === "text" && !value.whole;
  };
  const failure = ({ why, detail }: { why: string; detail?: string }): string =>
    why === "image" ? `The image isn't previewed here. ${detail ?? ""}` : why === "none" ? redactText(`There is no preview for ${p.attachment.content_type}.`) : why === "type" ? "The file's type changed; it can't be previewed." : "Could not load the preview.";
  return (
    <div ref={body} id={p.id} class="preview-body" data-testid="preview-body" data-kind={kind} tabIndex={0} role="tabpanel" aria-labelledby={tab.label}
      onScroll={() => {
        tab.top = body.scrollTop;
        tab.left = body.scrollLeft;
      }}>
      <Show when={loaded().state === "loading"}>
        <p class="muted" role="status">
          Loading preview…
        </p>
      </Show>
      <Show when={(() => { const v = loaded(); return v.state === "failed" ? v : null; })()}>
        {(why) => (
          <div class="preview-empty" data-testid="preview-unavailable">
            <p>{why().why === "report" ? why().detail : failure(why())}</p>
            <Show when={generic && why().why === "none"}>
              <Show when={eligible} fallback={<p>{p.attachment.size ? reportLimit : "The file is empty."}</p>}>
                <Button size="sm" onClick={() => { body.focus(); setCheck(true); }}>Check for HTML</Button>
              </Show>
            </Show>
            <Show when={why().why === "fetch"}>
              <Button size="sm" onClick={() => { body.focus(); setRetry(value => value + 1); }}>Retry</Button>
            </Show>
            <Button variant="primary" onClick={() => download(p.env, p.attachment, () => undefined)} testid="preview-download-fallback">
              {redactText(`Download ${p.attachment.name}`)}
            </Button>
          </div>
        )}
      </Show>
      <Show when={(() => { const value = loaded(); return value.state === "report" ? value : null; })()} keyed>
        {value => <Report tab={tab} panel={body} source={value.source}
          fallback={generic ? undefined : () => setLoaded({ state: "text", text: value.source, whole: true })} />}
      </Show>
      <Show when={(() => { const v = loaded(); return v.state === "image" ? v.url : null; })()}>
        {(url) => (
          // The header's Fit / Full size button is the keyboard control; a click on the image toggles it too.
          <div class="preview-image" data-zoom={mode() ? "actual" : "fit"}>
            <img src={url()} alt={redactText(p.attachment.name)} data-testid="preview-image" onLoad={resume} onClick={() => setMode(!mode())} />
          </div>
        )}
      </Show>
      <Show when={loaded().state === "text"}>
        <Show when={cut()}>
          <p class="preview-cut" data-testid="preview-cut">
            Showing the first {formatBytes(TEXT_PREVIEW_MAX)} of {formatBytes(p.attachment.size)}.{" "}
            <Show when={p.attachment.size <= SHOW_ALL_MAX} fallback={<>Download it for the rest.</>}>
              <Button variant="link" onClick={() => { tab.whole = true; body.focus(); setWhole(true); }} testid="preview-show-all">
                Show all
              </Button>
            </Show>
          </p>
        </Show>
        <Show when={csv()} fallback={
          <Show when={kind === "markdown" && !mode()} fallback={<pre class="preview-text" data-testid="preview-text">{text()}</pre>}>
            <div ref={markdown}>
              <Markdown text={text()} class="preview-markdown" testid="preview-markdown" />
            </div>
          </Show>
        }>
          {file => <CsvPreview text={file().text} masked={file().masked} tab={tab} panel={body} dismiss={p.env.dismissPreview} />}
        </Show>
      </Show>
    </div>
  );
}

function Information(props: { text: string; state: Signal<boolean> }): JSX.Element {
  const [open, setOpen] = props.state;
  let button!: HTMLButtonElement;
  onCleanup(() => setOpen(false));
  return (
    <>
      <Tooltip label={props.text}>
        <button type="button" class="ui-button ui-icon-button" data-size="sm" data-variant="ghost"
          ref={button} aria-label="File information" aria-haspopup="dialog" aria-expanded={open()}
          onClick={() => setOpen(!open())}>
          <InfoIcon />
        </button>
      </Tooltip>
      <Popover open={open()} anchor={() => button} role="dialog" label="File information" onClose={() => setOpen(false)}>
        <div class="preview-info">{props.text}</div>
      </Popover>
    </>
  );
}

export default function AttachmentPreview(props: PreviewProps): JSX.Element {
  const panel = uid("preview");
  const body = uid("contents");
  const information = createSignal(false);
  const [infoOpen, setInfoOpen] = information;
  let strip!: HTMLDivElement;
  const focus = (): void => {
    if (!strip.isConnected || props.blocked() || modalOpen()) return;
    strip.querySelector<HTMLElement>('[aria-selected="true"]')?.focus({ preventScroll: true });
    reveal();
  };
  const { tabs, selected, active, retry, select, remove, link } = previewTabs(props, focus);

  function edges(): void {
    strip.classList.toggle("before", strip.scrollLeft > 0);
    strip.classList.toggle("after", strip.scrollLeft + strip.clientWidth < strip.scrollWidth - 1);
  }

  function reveal(): void {
    const tab = strip.querySelector('[aria-selected="true"]')?.parentElement;
    if (!tab) return;
    const left = tab.offsetLeft - strip.scrollLeft;
    strip.scrollLeft += Math.min(0, left - 14) || Math.max(0, left + tab.offsetWidth + 14 - strip.clientWidth);
    edges();
  }

  onMount(() => {
    const onBodyKeyDown = (event: KeyboardEvent): void => {
      if (event.target !== document.body || event.key !== "Escape" || event.defaultPrevented || event.isComposing || event.repeat) return;
      if (modalOpen() || (!infoOpen() && document.querySelector("[data-ui-layer]"))) return;
      event.preventDefault();
      if (infoOpen()) setInfoOpen(false);
      else props.close(true);
    };
    document.body.addEventListener("keydown", onBodyKeyDown);
    onCleanup(() => document.body.removeEventListener("keydown", onBodyKeyDown));
    const observer = new ResizeObserver(reveal);
    observer.observe(strip);
    onCleanup(() => observer.disconnect());
  });
  createEffect(() => {
    tabs();
    active();
    queueMicrotask(reveal);
  });

  const wheel = (event: WheelEvent): void => {
    if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey || event.deltaX) return;
    const start = strip.scrollLeft;
    strip.scrollLeft += event.deltaY * (event.deltaMode ? 16 : 1);
    if (strip.scrollLeft !== start) event.preventDefault();
  };
  const keys = (event: KeyboardEvent, tab: PreviewTab): void => {
    if (event.altKey || event.ctrlKey || event.metaKey || event.shiftKey || event.isComposing) return;
    const key = event.key;
    let next: PreviewTab | null | undefined;
    if (key === "ArrowLeft" || key === "ArrowRight") next = stepAttachment(tabs(), tab.id, key === "ArrowRight" ? 1 : -1);
    else if (key === "Home" || key === "End") next = tabs().at(key === "Home" ? 0 : -1);
    else if (key === "Delete") {
      if (!event.repeat) remove(tab);
    } else return;
    event.preventDefault();
    if (next) select(next);
  };

  function actions(attachment: Attachment): JSX.Element {
    const tab = selected()!;
    const [mode, setMode] = tab.mode;
    const toggle = (): void => { setMode(!mode()); };
    const kind = previewKind(attachment.content_type);
    const [busy, setBusy] = createSignal(false);
    const [copied, setCopied] = createSignal("");
    const description = createMemo(() => {
      const list = tabs();
      const position = list.length > 1 ? ` · ${list.indexOf(tab) + 1} of ${list.length}` : "";
      return redactText(`${tab.title} · ${attachment.content_type} · ${formatBytes(attachment.size)} · @${attachment.uploader.name} · ${new Date(attachment.created_at).toLocaleDateString()}${position}`);
    });
    let timer: number | undefined;
    let disposed = false;
    onCleanup(() => {
      disposed = true;
      clearTimeout(timer);
      if (props.env.controller.reloading && document.activeElement?.closest(".preview-body, .preview-actions")) {
        queueMicrotask(() => { if (document.activeElement === document.body) focus(); });
      }
    });
    const feedback = (text: string): void => {
      if (disposed) return;
      setCopied(text);
      clearTimeout(timer);
      timer = window.setTimeout(() => setCopied(""), 3000);
    };
    const copy = (): void => {
      writeClipboard(redactText(location.href)).then(
        () => feedback("Link copied."),
        () => feedback("Copy the address from the address bar."),
      );
    };
    return (
      <>
        <Information text={description()} state={information} />
        <Show when={kind === "image"}>
          <IconButton size="sm" label={mode() ? "Fit" : "Full size"} icon={mode() ? FitIcon : FullIcon} onClick={toggle} testid="preview-zoom" />
        </Show>
        <Show when={kind === "markdown" || kind === "json"}>
          <IconButton size="sm" label={mode() ? "Rendered" : "View raw"} icon={mode() ? RenderIcon : RawIcon} onClick={toggle} testid="preview-raw" />
        </Show>
        <IconButton size="sm" label="Copy link" icon={LinkIcon} disabled={!!link()} onClick={copy} testid="preview-copy-link" />
        <IconButton size="sm" label={busy() ? "Downloading…" : "Download"} icon={DownloadIcon} busy={busy()} onClick={() => download(props.env, attachment, setBusy)} testid="preview-download" />
        <Show when={busy() || copied()}>
          <span class="preview-status" role="status" data-testid="preview-status">{busy() ? "Downloading…" : copied()}</span>
        </Show>
      </>
    );
  }

  return (
    <>
      <Divider controls={panel} />
      <section id={panel} class="preview" aria-label="Attachment preview" data-testid="attachment-preview" data-id={active()?.id}>
        <header class="preview-head">
          <div class="preview-tabs" ref={strip} role="tablist" aria-label="Open attachments" onScroll={edges} on:wheel={wheel}>
            <For each={tabs()}>{tab => {
              const current = () => selected() === tab;
              const title = createMemo(() => props.blocked() ? "Attachment" : redactText(tab.title));
              const close = () => `Close ${title()}`;
              return (
                <div class="preview-tab" role="presentation">
                  <button type="button" role="tab" id={tab.label} aria-controls={body} aria-selected={current()} tabIndex={current() ? 0 : -1}
                    title={title()} aria-label={title()} onKeyDown={event => keys(event, tab)} onClick={() => select(tab)}>{props.blocked() ? "Attachment" : redactText(tab.name)}</button>
                  <Tooltip label={close()}>
                    <button type="button" class="ui-button ui-icon-button" data-variant="ghost" data-size="sm" aria-label={close()}
                      tabIndex={current() ? 0 : -1} onClick={() => remove(tab)}><CloseIcon /></button>
                  </Tooltip>
                </div>
              );
            }}</For>
          </div>
          <div class="preview-actions" role="group" aria-label="Attachment actions">
            <Show when={active()} keyed>{actions}</Show>
            <IconButton size="sm" label="Close all tabs" icon={CloseIcon} shortcut="Escape" testid="preview-close" onClick={() => props.close(true)} />
          </div>
        </header>
        <Show when={active()} keyed fallback={
          <div id={body} class="preview-body preview-empty" role="status">
            <Show when={retry()} fallback="Loading preview…">
              <p>Could not load the preview.</p>
              <Button variant="primary" onClick={() => { retry()?.(); focus(); }}>Retry</Button>
            </Show>
          </div>
        }>
          {attachment => <Body env={props.env} attachment={attachment} tab={selected()!} id={body} />}
        </Show>
      </section>
    </>
  );
}
