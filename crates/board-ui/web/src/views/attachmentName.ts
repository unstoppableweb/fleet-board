import { redactText } from "../safeLinks";

function attachmentFileName(headers?: Headers): string {
  const disposition = headers?.get("Content-Disposition") ?? "";
  const encoded = /^attachment; filename\*=UTF-8''([-\w.!#$&+^`|~%]+)$/i.exec(disposition)?.[1];
  try {
    return decodeURIComponent(encoded ?? "attachment");
  } catch {
    return "attachment";
  }
}

/** Saves a Blob with the daemon's suggested filename. */
export function saveBlob(blob: Blob, headers?: Headers): void {
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = redactText(attachmentFileName(headers));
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
