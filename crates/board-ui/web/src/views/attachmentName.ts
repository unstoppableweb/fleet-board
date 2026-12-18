import { redactText } from "../safeLinks";

export function attachmentName(path: string): string {
  const name = redactText(redactText(path).split("/").at(-1) ?? "");
  return !name || /[\\\p{Cc}\p{Bidi_Control}]|[. ]$/u.test(name) ? "attachment" : name;
}
