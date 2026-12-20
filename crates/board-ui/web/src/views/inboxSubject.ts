import type { MessageSummary } from "../api/types";
import { redactText } from "../safeLinks";

type SubjectFields = Pick<MessageSummary, "kind" | "topic" | "subject" | "ref">;

const COMMENT_PREFIX = /^(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) commented on /;
const MENTION_PREFIX = /^(?:(?:@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…)|comment author) mentioned you in a comment on|@(?:[a-z0-9][a-z0-9._-]{0,63}|bat_…) mentioned you in (?:task|project)) /;

export function inboxSubject(message: SubjectFields): {
  subject: string;
  text: string;
  ref?: { slug: string; number: string };
} {
  // Redact the whole subject before splitting it into separately displayed text.
  const subject = redactText(message.subject || "(no subject)");
  if (message.kind !== "notification" || !message.ref?.item) return { subject, text: subject };

  // Summaries carry stable IDs but no slug or number. Use the reference at
  // the start of the daemon's template, before any item title.
  const template = message.topic === "comment" ? COMMENT_PREFIX : message.topic === "mentioned" ? MENTION_PREFIX : undefined;
  const prefix = template?.exec(subject)?.[0];
  if (template && !prefix) return { subject, text: subject };
  const rest = subject.slice(prefix?.length ?? 0);
  const match = /^([a-z0-9][a-z0-9-]{0,39})(#[1-9]\d{0,19})(?= |$)/.exec(rest);
  const [, slug, number] = match ?? [];
  if (!match || !slug || !number) return { subject, text: subject };
  const title = rest.slice(match[0].length).trimStart();
  const action = prefix?.trimEnd();
  return { subject, text: action ? (title ? `${title} · ${action}` : action) : title, ref: { slug, number } };
}

export function inboxHeading(message: Pick<MessageSummary, "kind" | "subject">, itemTitle?: string): string {
  const raw = message.subject || "(no subject)";
  // Count the received subject before trimming or redacting it.
  const capped = message.kind === "notification" && [...raw].length >= 200;
  const subject = redactText(raw).trimEnd();
  const title = itemTitle && redactText(itemTitle);
  if (title && !subject.includes(title)) return title;
  return capped && !subject.endsWith("…") ? `${subject}…` : subject;
}
