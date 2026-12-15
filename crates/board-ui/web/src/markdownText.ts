import { inlineText, parseMarkdown, redactText, type Block } from "./markdown";

/**
 * The text `raw` shows once rendered: each block's text,
 * redacted as `parseMarkdown` redacts it, one block to a line, with no
 * Markdown syntax. For plain-text excerpts of Markdown (the board activity's
 * comments and questions), so an excerpt shows what the rendered text shows,
 * and a token the renderer hides (wrapped onto a quote's next line, split by
 * markup) is hidden there too.
 */
export function markdownText(raw: string): string {
  const lines: string[] = [];
  const walk = (list: readonly Block[]): void => {
    for (const block of list) {
      if (block.t === "p" || block.t === "h") lines.push(inlineText(block.c));
      else if (block.t === "pre") lines.push(block.v);
      else if (block.t === "quote") walk(block.c);
      else if (block.t === "list") for (const item of block.items) walk(item);
      else if (block.t === "table") for (const row of [block.head, ...block.rows]) lines.push(row.map(inlineText).join(" "));
    }
  };
  walk(parseMarkdown(raw));
  // The text as it is put together, scanned once more: two blocks join with
  // one line break, which a token can cross (G2-5).
  return redactText(lines.join("\n"));
}
