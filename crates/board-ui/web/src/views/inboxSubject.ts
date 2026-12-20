import type { MessageSummary } from "../api/types";
import { redactText } from "../safeLinks";

type SubjectFields = Pick<MessageSummary, "kind" | "topic" | "subject" | "ref">;

const COMMENT_PREFIX = /^(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) commented on /;
const MENTION_PREFIX = /^(?:(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) mentioned you in a comment on|@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…) mentioned you in (?:task|project)) /;

function subjectParts(message: SubjectFields, subject: string) {
  if (message.kind !== "notification" || !message.ref?.item) return;
  // Summaries carry stable IDs but no slug or number. Use the reference at
  // the start of the daemon's template, before any item title.
  const template = message.topic === "comment" ? COMMENT_PREFIX : message.topic === "mentioned" ? MENTION_PREFIX : undefined;
  const prefix = template?.exec(subject)?.[0];
  if (template && !prefix) return;
  const rest = subject.slice(prefix?.length ?? 0);
  const match = /^([a-z0-9][a-z0-9-]{0,39})(#[1-9]\d{0,19})(?= |$)/.exec(rest);
  if (!match) return;
  return { ref: { slug: match[1], number: match[2] }, text: rest.slice(match[0].length).trimStart(), action: prefix?.trimEnd() };
}

export function inboxSubject(message: SubjectFields) {
  // Redact the whole subject before splitting it into separately displayed text.
  const subject = redactText(message.subject || "(no subject)");
  const parts = subjectParts(message, subject);
  if (!parts) return { subject, text: subject };
  const { ref, text, action } = parts;
  return { subject, ref, text: action ? (text ? `${text} · ${action}` : action) : text };
}

export function inboxHeading(message: SubjectFields, itemTitle?: string) {
  const raw = message.subject || "(no subject)";
  // Older notices can reach the limit without a clipping marker.
  const capped = message.kind === "notification" && [...raw].length >= 200;
  let subject = redactText(raw).trimEnd();
  const title = message.kind === "notification" && itemTitle ? redactText(itemTitle) : "";
  const parts = subjectParts(message, subject);
  let subjectTitle = parts?.text;
  if (subjectTitle && !parts?.action) {
    const separator = subjectTitle.lastIndexOf(": ");
    subjectTitle = separator < 0 ? undefined : subjectTitle.slice(0, separator);
  }
  const clipped = subject.endsWith("…") || subjectTitle?.endsWith("…");
  if (capped && !clipped) subject += "…";
  return title && (capped || clipped || subjectTitle !== title) ? { subject, itemTitle: title } : { subject };
}
