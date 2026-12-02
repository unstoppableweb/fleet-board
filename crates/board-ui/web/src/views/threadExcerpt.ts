// A resolved thread's line shows its root's first line as plain text.
// Its own module, so the thread card's lazy chunk carries it
// and the token-redaction tests (markdown.test.ts) reach it without a DOM.
import { inlineText, parseMarkdown, type Block } from "../markdown";
import { cutTokenStart } from "../cutToken";
import { redactText } from "../safeLinks";

/** The plain text of a block: a paragraph's or heading's inlines, the first text inside a quote or list. */
function blockText(block: Block): string {
  switch (block.t) {
    case "p":
    case "h":
      return inlineText(block.c);
    case "pre":
      return block.v;
    case "quote":
      return firstText(block.c);
    case "list":
      return firstText(block.items.flat());
    case "table":
      return block.head.map(inlineText).join(" ");
    case "hr":
      return "";
  }
}

function firstText(blocks: readonly Block[]): string {
  for (const block of blocks) {
    const text = blockText(block).trim();
    if (text !== "") return text;
  }
  return "";
}

/**
 * The first line of a comment, as plain text for a resolved thread's line,
 * with every token redacted (a security boundary, markdown.test.ts). The
 * text comes from `parseMarkdown`, the parse that the renderer uses: it
 * redacts the whole source before it reads any markup, and again across the
 * pieces of each inline run after the parse, so no emphasis, code, quote,
 * list or line break can split a token out of reach (PR #132 review runs 1
 * to 3). The line is then redacted again, and cut before a token that it
 * ends inside.
 */
export function resolvedExcerpt(body: string): string {
  const blocks = parseMarkdown(body);
  const lines = firstText(blocks)
    .split("\n")
    .filter((l) => l.trim() !== "");
  const shown = redactText(lines[0]?.trim() ?? "");
  // A token that the line ends inside (the next line holds the rest): the
  // redactor decides where it starts (gate G5), and it is cut there. Nothing
  // else is masked: the exact reading leaves a named limit visible (G2-8).
  // A comment that is one paragraph, heading or code block of one line has
  // no rest, so nothing is probed there; any other comment is probed (fail
  // closed).
  const whole = blocks.length === 1 && /^(?:p|h|pre)$/.test(blocks[0]?.t ?? "") && lines.length === 1;
  const open = whole ? null : cutTokenStart(shown);
  return open === null ? shown : `${shown.slice(0, open)}\u2026`;
}
