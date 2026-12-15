import { parseMarkdown } from "../markdown";
import { blocksDom, MAX_RENDER_NODES, type MarkdownMentions } from "../markdownDom";
import type { TaskRefScope } from "./ItemPanel";
import "../styles/task-refs.css";

export function render(_scope: TaskRefScope, text: string, mentions: MarkdownMentions | undefined, _previous: Node[] | undefined): Node[] {
  const blocks = parseMarkdown(text, mentions?.spans, mentions?.label);
  return blocksDom<Node>(blocks, document, mentions, { left: MAX_RENDER_NODES });
}
