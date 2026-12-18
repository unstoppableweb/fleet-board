import { loadTokenTable, redactParts } from "../safeLinks";
import { TEXT_PREVIEW_MAX } from "../store/attachmentPreview";
import { imageBudgetProblem, imageInfo, MAX_IMAGE_PIXELS } from "../store/imageInfo";
import { redactShown } from "./previewCut";

export const reportLimit = "HTML preview needs the complete file. The limit is 256 KB.";
export const essence = (type: string) => type.split(";", 1)[0]!.trim().toLowerCase();
export const looksLikeReport = (text: string) => /^\s*<(?:!doctype\s+html|html)(?=[\s>])/i.test(text);

export async function readReport(blob: Blob, size: number, type: string) {
  const refused = (detail: string) => ({ state: "failed", why: "report", detail } as const);
  if (!size) return refused("The file is empty.");
  if (size > TEXT_PREVIEW_MAX || blob.size !== size) return refused(reportLimit);
  if (essence(blob.type) !== essence(type)) return refused("The file type changed.");
  let html: string;
  try {
    html = new TextDecoder("utf-8", { fatal: true }).decode(await blob.arrayBuffer());
  } catch {
    return refused("HTML preview needs UTF-8 text.");
  }
  if (html.includes("\0") || !looksLikeReport(html)) return refused("No HTML document found.");
  try {
    await loadTokenTable();
  } catch {
    return refused("Reload the page to check this report.");
  }
  return { state: "report", source: redactShown(html, true) === html ? html : "" } as const;
}

function projectionProblem(groups: unknown, size: number): ReportState | undefined {
  if (!Array.isArray(groups) || groups.length !== 7) return "limit";
  const images = groups.pop();
  for (const [index, parts] of groups.entries()) {
    let left = index === 4 ? 3 * TEXT_PREVIEW_MAX : size;
    if (!Array.isArray(parts) || parts.length > 2 * TEXT_PREVIEW_MAX ||
        parts.some(part => typeof part !== "string" || (left -= part.length) < 0)) return "limit";
    const joined = parts.join("");
    if (parts.some(part => redactShown(part, true) !== part) || redactShown(joined, true) !== joined ||
        redactParts(parts).join("") !== joined) return "blocked";
  }
  if (!Array.isArray(images)) return "limit";
  let pixels = 4 * MAX_IMAGE_PIXELS;
  for (const bytes of images) {
    if (!(bytes instanceof Uint8Array)) return "limit";
    const info = imageInfo(bytes);
    if (!info || imageBudgetProblem(info) || (pixels -= info.width * info.height * info.frames) < 0) return "complex";
  }
}

export type ReportState = "loading" | "loaded" | "blocked" | "failed" | "source" | "limit" | "complex";

export function showReport(host: HTMLElement, html: string, source: boolean, status: (state: ReportState | "markup") => void) {
  const frame = document.createElement("iframe");
  const challenge = "v1:" + Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, "0")).join("");
  let port: MessagePort | undefined;
  let stage: "start" | "ready" | "check" | "approved" | "loaded" | "closed" = "start";
  const timer = window.setTimeout(() => close("failed"), 10000);
  function close(result?: ReportState | "markup") {
    if (stage === "closed") return;
    stage = "closed";
    clearTimeout(timer);
    window.removeEventListener("message", ready);
    port?.close();
    frame.onload = null;
    frame.remove();
    if (result) status(result);
  }
  function receive({ ports, data }: MessageEvent) {
    if (ports.length || data === "failed") return close("failed");
    if (stage === "check") {
      try {
        if (data === "blocked") return close("markup");
        const problem = projectionProblem(data, new Blob([html]).size);
        if (problem) return close(problem);
      } catch {
        return close("failed");
      }
      if (source) return close("source");
      stage = "approved";
      port!.postMessage("approved");
    } else if (stage === "approved") {
      if (data === "complex") return close("complex");
      if (data !== "loaded") return close("failed");
      stage = "loaded";
      clearTimeout(timer);
      status("loaded");
    } else close("failed");
  }
  function ready(event: MessageEvent) {
    if (stage !== "ready" || event.source !== frame.contentWindow || event.origin !== "null" ||
        event.data !== challenge || event.ports.length !== 1) return;
    window.removeEventListener("message", ready);
    stage = "check";
    port = event.ports[0]!;
    port.onmessage = receive;
    port.onmessageerror = () => close("failed");
    port.postMessage(html);
  }
  window.addEventListener("message", ready);
  frame.title = "Isolated report";
  frame.referrerPolicy = "no-referrer";
  frame.setAttribute("sandbox", "allow-scripts");
  frame.onload = () => {
    if (stage !== "start") return close("failed");
    stage = "ready";
    frame.contentWindow?.postMessage(challenge, "*");
  };
  frame.src = "/attachment-viewer/v1";
  host.append(frame);
  return () => close();
}
