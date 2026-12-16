// Turns the markdown tree (`markdown.ts`) into DOM nodes with
// `createElement` and `createTextNode` only: every piece of source text
// becomes a text node, the only attributes ever set are a link's checked
// `href` (plus fixed `rel`/`target`) and an ordered list's numeric `start`,
// and on a mention's `span` the fixed class `mention`, its agent id
// (`data-agent`, checked as an id) and handle (`title`, checked as a name);
// on an access link to this daemon's `span`, the fixed class
// `unlinked` and the fixed title "Sign-in link removed". A mention's label
// and title show no token.
// Framework-agnostic (a minimal document interface) so it is unit-tested
// without a browser.
import type { AgentRef } from "./api/types";
import { inlineText, parseMarkdown, redactText, safeHref, UNLINKED_TITLE, type Block, type Inline } from "./markdown";
import { isAgentId, isAgentName, type MentionSpan } from "./mentions";

/** The element tags this renderer may create; nothing else is ever built. */
export const MARKDOWN_TAGS = new Set([
  "p", "h3", "h4", "h5", "h6", "pre", "code", "blockquote", "ul", "ol", "li", "hr", "em", "strong", "del", "a", "span",
  "table", "thead", "tbody", "tr", "th", "td",
]);

/**
 * The most nodes (elements and text) one document builds, give or take a few
 * per open element (bounded by the parser's nesting limits). Past it the rest
 * of the document is still shown, as plain text: what is left of each open
 * element's children becomes one text node, so a dense file never builds an
 * unbounded DOM.
 */
export const MAX_RENDER_NODES = 20_000;

/** How many children one `append` call takes: a spread of an unbounded list overflows the stack. */
const APPEND_BATCH = 1024;

/** The nodes one document may still build. */
interface Budget<N = unknown> {
  left: number;
  replace?: (inline: Extract<Inline, { t: "text" }>, budget: Budget) => N | undefined;
}

/** The mentions of the text being built, and how a mentioned agent is named now. */
export interface MarkdownMentions {
  /** String indexes into the source (`mentionSpans`); re-checked against it by the parser. */
  spans: readonly MentionSpan[];
  /** The text shown for the agent (`@` and its current display name, else its handle). */
  label(agent: AgentRef): string;
}

export interface MdElement<N> {
  setAttribute(name: string, value: string): void;
  append(...nodes: N[]): void;
}

/** The part of `Document` the renderer uses. */
export interface MdDocument<N> {
  createElement(tag: string): MdElement<N> & N;
  createTextNode(text: string): N;
}

/** Heading levels start below the panel titles (h2): `#` is an h3, `####` and deeper an h6. */
function headingTag(level: number): string {
  return `h${Math.min(6, Math.max(1, level) + 2)}`;
}

export function buildMarkdown<N>(source: string, doc: MdDocument<N>, mentions?: MarkdownMentions): N[] {
  return blocksDom(parseMarkdown(source, mentions?.spans, mentions?.label), doc, mentions, { left: MAX_RENDER_NODES });
}

/** Appends `nodes` in batches. */
function appendAll<N>(parent: MdElement<N>, nodes: readonly N[]): void {
  for (let i = 0; i < nodes.length; i += APPEND_BATCH) parent.append(...nodes.slice(i, i + APPEND_BATCH));
}

/** A text node, counted against the budget (it may run it below zero by one per open element). */
function text<N>(doc: MdDocument<N>, value: string, budget: Budget): N {
  budget.left -= 1;
  return doc.createTextNode(value);
}

/** A text node of prose, any access link in it redacted (`redactText`); code stays as written. */
function prose<N>(doc: MdDocument<N>, value: string, budget: Budget): N {
  return text(doc, redactText(value), budget);
}

/** The plain text of blocks, for what is left once the budget runs out. */
function blocksText(blocks: readonly Block[]): string {
  return blocks.map(blockText).join("\n\n");
}

function blockText(block: Block): string {
  switch (block.t) {
    case "p":
    case "h":
      return inlineText(block.c);
    case "pre":
      return block.v;
    case "quote":
      return blocksText(block.c);
    case "list":
      return block.items.map(blocksText).join("\n");
    case "table":
      return [block.head, ...block.rows].map((row) => row.map(inlineText).join(" | ")).join("\n");
    case "hr":
      return "";
  }
}

/**
 * A mention as a `span.mention` holding one text node (the agent's name as
 * `label` gives it); its id and handle only when they are well-formed. The
 * label and the title are agent-written text, so neither shows a token
 * (`redactText` P1-2).
 */
export function mentionDom<N>(doc: MdDocument<N>, agent: AgentRef, label: string): N {
  const span = element(doc, "span");
  span.setAttribute("class", "mention");
  if (isAgentId(agent.id)) span.setAttribute("data-agent", agent.id);
  if (isAgentName(agent.name)) span.setAttribute("title", redactText(`@${agent.name}`));
  span.append(doc.createTextNode(redactText(label)));
  return span;
}

function element<N>(doc: MdDocument<N>, tag: string, budget?: Budget): MdElement<N> & N {
  if (!MARKDOWN_TAGS.has(tag)) throw new Error(`markdown: unexpected tag ${tag}`);
  if (budget !== undefined) budget.left -= 1;
  return doc.createElement(tag);
}

export function blocksDom<N>(blocks: readonly Block[], doc: MdDocument<N>, m: MarkdownMentions | undefined, budget: Budget<N>): N[] {
  const out: N[] = [];
  for (let i = 0; i < blocks.length; i += 1) {
    if (budget.left <= 0) {
      // The rest of the document as one plain-text block.
      out.push(prose(doc, blocksText(blocks.slice(i)), budget));
      break;
    }
    out.push(blockDom(blocks[i] as Block, doc, m, budget));
  }
  return out;
}

function blockDom<N>(block: Block, doc: MdDocument<N>, m: MarkdownMentions | undefined, budget: Budget<N>): N {
  switch (block.t) {
    case "p": {
      const p = element(doc, "p", budget);
      appendAll(p, inlinesDom(block.c, doc, m, budget));
      return p;
    }
    case "h": {
      const h = element(doc, headingTag(block.level), budget);
      appendAll(h, inlinesDom(block.c, doc, m, budget));
      return h;
    }
    case "pre": {
      const pre = element(doc, "pre", budget);
      const code = element(doc, "code", budget);
      code.append(text(doc, block.v, budget));
      pre.append(code);
      return pre;
    }
    case "quote": {
      const quote = element(doc, "blockquote", budget);
      appendAll(quote, blocksDom(block.c, doc, m, budget));
      return quote;
    }
    case "list": {
      const list = element(doc, block.ordered ? "ol" : "ul", budget);
      if (block.ordered && block.start !== 1 && Number.isSafeInteger(block.start)) list.setAttribute("start", String(block.start));
      for (let i = 0; i < block.items.length; i += 1) {
        if (budget.left <= 0) {
          // The remaining items as one plain-text item.
          const li = element(doc, "li");
          li.append(prose(doc, block.items.slice(i).map(blocksText).join("\n"), budget));
          list.append(li);
          break;
        }
        const item = block.items[i] as readonly Block[];
        const li = element(doc, "li", budget);
        // A tight item (one paragraph) holds its text directly.
        const only = item.length === 1 ? item[0] : undefined;
        if (only?.t === "p") appendAll(li, inlinesDom(only.c, doc, m, budget));
        else appendAll(li, blocksDom(item, doc, m, budget));
        list.append(li);
      }
      return list;
    }
    case "table": {
      // A column's alignment is a fixed attribute value the stylesheet reads (no inline style: CSP).
      const cell = (tag: "th" | "td", inlines: readonly Inline[], column: number): N => {
        const node = element(doc, tag, budget);
        const align = block.align[column];
        if (align === "left" || align === "center" || align === "right") node.setAttribute("data-align", align);
        appendAll(node, inlinesDom(inlines, doc, m, budget));
        return node;
      };
      const table = element(doc, "table", budget);
      const head = element(doc, "thead", budget);
      const headRow = element(doc, "tr", budget);
      appendAll(headRow, block.head.map((inlines, column) => cell("th", inlines, column)));
      head.append(headRow);
      table.append(head);
      if (block.rows.length > 0) {
        const body = element(doc, "tbody", budget);
        const rows: N[] = [];
        for (let i = 0; i < block.rows.length; i += 1) {
          if (budget.left <= 0) {
            // The remaining rows as one plain-text row, so the table keeps its shape.
            const tr = element(doc, "tr");
            const td = element(doc, "td");
            td.append(prose(doc, block.rows.slice(i).map((row) => row.map(inlineText).join(" | ")).join("\n"), budget));
            tr.append(td);
            rows.push(tr);
            break;
          }
          const tr = element(doc, "tr", budget);
          appendAll(tr, (block.rows[i] as readonly (readonly Inline[])[]).map((inlines, column) => cell("td", inlines, column)));
          rows.push(tr);
        }
        appendAll(body, rows);
        table.append(body);
      }
      return table;
    }
    case "hr":
      return element(doc, "hr", budget);
  }
}

function inlinesDom<N>(inlines: readonly Inline[], doc: MdDocument<N>, m: MarkdownMentions | undefined, budget: Budget<N>, inLink = false): N[] {
  const out: N[] = [];
  let plain = "";
  for (let i = 0; i < inlines.length; i += 1) {
    if (budget.left <= 0) {
      // The rest of this run as one text node.
      out.push(prose(doc, inlineText(inlines.slice(i)), budget));
      break;
    }
    const inline = inlines[i] as Inline;
    switch (inline.t) {
      case "text": {
        const link = inLink || inline.literal ? undefined : budget.replace?.(inline, budget);
        if (link === undefined) plain += inline.v;
        if (plain && (link !== undefined || inlines[i + 1]?.t !== "text")) {
          out.push(prose(doc, plain, budget));
          plain = "";
        }
        if (link !== undefined) out.push(link);
        break;
      }
      case "mention":
        // Inside a link (the parser never puts one there) or without a namer: its source text.
        if (inLink || m === undefined) out.push(text(doc, inline.v, budget));
        else {
          budget.left -= 2;
          // The label the post-parse pass redacted with its run (`redactRun`).
          out.push(mentionDom(doc, inline.agent, inline.label ?? m.label(inline.agent)));
        }
        break;
      case "code": {
        const code = element(doc, "code", budget);
        code.append(text(doc, inline.v, budget));
        out.push(code);
        break;
      }
      case "em":
      case "strong":
      case "del": {
        const node = element(doc, inline.t, budget);
        appendAll(node, inlinesDom(inline.c, doc, m, budget, inLink));
        out.push(node);
        break;
      }
      case "unlinked": {
        // An access link to this daemon: its label or redacted destination, never an anchor.
        const span = element(doc, "span", budget);
        span.setAttribute("class", "unlinked");
        span.setAttribute("title", UNLINKED_TITLE);
        appendAll(span, inlinesDom(inline.c, doc, m, budget, true));
        out.push(span);
        break;
      }
      case "link": {
        // The parser only produces links for checked targets; check again
        // here so this module is safe on its own.
        const href = safeHref(inline.href);
        if (href === null) {
          for (const node of inlinesDom(inline.c, doc, m, budget, true)) out.push(node);
          break;
        }
        const a = element(doc, "a", budget);
        a.setAttribute("href", href);
        a.setAttribute("rel", "noopener noreferrer nofollow");
        a.setAttribute("target", "_blank");
        appendAll(a, inlinesDom(inline.c, doc, m, budget, true));
        out.push(a);
        break;
      }
    }
  }
  return out;
}
