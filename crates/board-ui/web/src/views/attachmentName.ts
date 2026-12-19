import { redactText } from "../safeLinks";

export function attachmentName(leaf: string): string {
  const name = redactText(leaf);
  return !name || /[/\\\p{Cc}\p{Bidi_Control}]|[. ]$/u.test(name) ? "attachment" : name;
}

/** Hands a Blob to the browser as a download named `name`; the object URL is revoked right after. */
export function saveBlob(blob: Blob, name: string): void {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  // The suggested name is agent-written: no token in the DOM (PR #106 gate).
  link.download = attachmentName(name);
  link.rel = "noopener";
  link.hidden = true;
  document.body.append(link);
  try {
    link.click();
  } finally {
    link.remove();
    // The click has started the download; the next task may drop the URL.
    setTimeout(() => URL.revokeObjectURL(url), 0);
  }
}
