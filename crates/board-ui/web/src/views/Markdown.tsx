// Renders agent-written markdown (descriptions, comments, status messages,
// board instructions) as DOM nodes built one by one: no HTML string ever
// reaches the page (no `innerHTML`), so raw HTML in the source is only text.
import { createMemo, type JSX } from "solid-js";
import type { AgentRef, MentionOccurrence } from "../api/types";
import { buildMarkdown, mentionDom } from "../markdownDom";
import { mentionSpans, titleParts } from "../mentions";
import "./panelStyles";

/** How a mentioned agent is shown now (`@` and its display name, else its handle). */
export type MentionNamer = (agent: AgentRef) => string;

/**
 * Markdown as DOM. Soft line breaks are kept (`white-space: pre-line` on
 * the blocks), as agents write line-oriented text. `mentions` are the
 * daemon's occurrences for exactly this text (byte offsets); each that
 * still reads as `@name` here renders as a mention named by `namer`.
 */
export function Markdown(props: { text: string; class?: string; testid?: string; mentions?: readonly MentionOccurrence[]; namer?: MentionNamer }): JSX.Element {
  const nodes = createMemo(() => {
    const namer = props.namer;
    const spans = namer ? mentionSpans(props.text, props.mentions) : [];
    return buildMarkdown(props.text, document, namer && spans.length > 0 ? { spans, label: namer } : undefined);
  });
  return (
    <div class={props.class ? `md ${props.class}` : "md"} data-testid={props.testid}>
      {nodes()}
    </div>
  );
}

/**
 * Plain text (a title) with its mentions, each as the markdown renderer
 * builds one; the text between them shows no sign-in token (`redactText`).
 * A token can't run into a mention: the characters around
 * one never continue a name.
 */
export function MentionText(props: { text: string; mentions?: readonly MentionOccurrence[]; namer?: MentionNamer }): JSX.Element {
  const nodes = createMemo(() => {
    const namer = props.namer;
    const parts = titleParts(props.text, namer ? mentionSpans(props.text, props.mentions) : [], namer ?? (() => ""));
    return parts.map((part) => (typeof part === "string" ? part : mentionDom(document, part.agent, part.label)));
  });
  return <>{nodes()}</>;
}
