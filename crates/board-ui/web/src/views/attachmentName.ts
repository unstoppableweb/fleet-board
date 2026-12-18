import type { Attachment } from "../api/types";
import { redactText } from "../safeLinks";

export function attachmentPath(file: Attachment, paths?: boolean): string | undefined {
  if (paths && typeof file.path === "string" && file.path.includes("/")) return file.path;
}

export function attachmentName(leaf: string): string {
  const name = redactText(leaf);
  return !name || /[/\\\p{Cc}\p{Bidi_Control}]|[. ]$/u.test(name) ? "attachment" : name;
}
