import type { MessageSummary } from "../api/types";
import { redactText } from "../safeLinks";

type SubjectFields = Pick<MessageSummary, "kind" | "topic" | "subject" | "ref">;

const COMMENT_PREFIX = /^(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) commented on /;
const MENTION_PREFIX = /^(?:(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) mentioned you in a comment on|@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…) mentioned you in (?:task|project)) /;
const SUFFIX_TOPICS = ["status", "owner", "waiting_on", "deps_cleared", "subscribe", "reaction", "duplicate", "board", "item_created"];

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
  let capped = message.kind === "notification" && [...raw].length >= 200;
  let subject = redactText(raw).trimEnd();
  const title = message.kind === "notification" && itemTitle ? redactText(itemTitle) : "";
  const parts = subjectParts(message, subject);
  let subjectTitle = parts?.action ? parts.text : undefined;
  let clipped = subject.endsWith("…");
  if (parts && !parts.action && SUFFIX_TOPICS.includes(message.topic ?? "")) {
    const first = parts.text.indexOf(": ");
    const last = parts.text.lastIndexOf(": ");
    if (last < 0) capped = true;
    else {
      const suffix = parts.text.slice(last + 2);
      capped ||= message.topic === "status" && suffix !== "Moved into a done status" &&
        !parts.text.includes(" → ", first + 2);
      const before = parts.text.slice(0, last);
      clipped ||= before.endsWith("…");
      if (first === last) subjectTitle = before;
    }
  }
  if (capped && !clipped) subject += "…";
  return title && (capped || clipped || subjectTitle !== title) ? { subject, itemTitle: title } : { subject };
}
