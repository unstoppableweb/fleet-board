import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { inlineText, MAX_INLINE_DEPTH, MAX_TABLE_CELLS, parseInline, parseMarkdown, redactText, safeHref, shownTarget, type Block, type Inline } from "./markdown";
import { markdownText } from "./markdownText";
import { loadTokenTable, redactEdits, redactTracked } from "./safeLinks";
import * as safeLinks from "./safeLinks";
import { countScans } from "./testScans";
import { countWork } from "./workMeter";
import tokenShape from "../../../board-core/tests/vectors/token-shape.json?raw";

/**
 * The timeout of a test that checks linearity (PR #138
 * review run 1). Each such test renders about 7.5 times the input of one
 * full-size render (two work counts, five timed runs at each scale), so
 * vitest's default 5,000 ms can stop it on a loaded runner. 30,000 ms is
 * about 34 times the slowest case on a Mac (880 ms). Only a hang hits it.
 */
const LINEAR_TIMEOUT_MS = 30_000;

// The named references are a lazy chunk: every case here reads with them, but the one that tests the load.
beforeAll(() => loadTokenTable());

/**
 * The fastest of five runs of `run` at scale 1 and at scale 4 (load only adds
 * time, so the fastest run is the best reading). Linear work grows about 4
 * times; quadratic work grows 16 times. The result is printed and never fails
 * a test: a loaded runner can slow one scale and not the other. The step
 * counts beside each call are the proof of linear work.
 */
function linearTime(run: (scale: number) => void): { small: number; large: number } {
  let small = Number.POSITIVE_INFINITY;
  let large = Number.POSITIVE_INFINITY;
  for (let i = 0; i < 5; i += 1) {
    for (const scale of [1, 4]) {
      const started = performance.now();
      run(scale);
      const took = performance.now() - started;
      if (scale === 1) small = Math.min(small, took);
      else large = Math.min(large, took);
    }
  }
  return { small: Math.round(small), large: Math.round(large) };
}
import { blocksDom, buildMarkdown, MARKDOWN_TAGS, MAX_RENDER_NODES, type MarkdownMentions, type MdDocument, type MdElement } from "./markdownDom";
import { CHIP_NODES, taskRefPass } from "./taskRefPass";
import { byteOffsetsToIndexes, mentionSpans } from "./mentions";
import { mentionLabel } from "./mentionOutcome";
import { hiddenNote, projectTokens, tokenMarker } from "./tokenProjection";
import { contextHref } from "./questions";
import { resolvedExcerpt } from "./views/threadExcerpt";
import { redactShown, withheldTail, PREVIEW_OVERREAD } from "./views/previewCut";
import { TEXT_PREVIEW_MAX } from "./store/attachmentPreview";
import { titleParts } from "./mentions";
import { buildVector, GAP, gate2Form, gate2Preview, gateForm, gatePreview, gateTitle, PREFIX, seededBody, type VectorStep } from "./testForms";
import { hashQuery, parseRoute, parseUnifiedRoute } from "./route";
import { here } from "./address";
import type { AgentRef, MentionOccurrence } from "./api/types";

/**
 * A failure label for a source that may hold a token: every token= value
 * (any spelling), every fake fixture word, board-format tokens and long
 * base32 tails replaced, so a failing assertion never prints one (PR #90's
 * gate, P2-8).
 */
const safeLabel = (source: string): string =>
  source
    .replace(/((?:t|%74|%54)(?:o|%6f|%4f)(?:k|%6b|%4b)(?:e|%65|%45)(?:n|%6e|%4e)(?:=|%3d))[^\s&#?)"'\]>]*/gi, "$1<value>")
    .replace(/[\w%-]*fake[\w%-]*/gi, "<fake>")
    .replace(/bat(?:\\?_|%5f)[a-z2-7%]{8,}/gi, "bat_<token>")
    .replace(/[a-z2-7]{16,}/gi, "<tail>");

// ---- A fake DOM that records everything the renderer does ------------------

interface FakeNode {
  tag: string | null;
  text?: string;
  attrs: Record<string, string>;
  children: FakeNode[];
}

function fakeDocument(): { doc: MdDocument<FakeNode>; created: string[]; attributes: Array<[string, string, string]> } {
  const created: string[] = [];
  const attributes: Array<[string, string, string]> = [];
  const doc: MdDocument<FakeNode> = {
    createElement(tag: string) {
      created.push(tag);
      const node: FakeNode & MdElement<FakeNode> = {
        tag,
        attrs: {},
        children: [],
        setAttribute(name: string, value: string) {
          attributes.push([tag, name, value]);
          node.attrs[name] = value;
        },
        append(...nodes: FakeNode[]) {
          node.children.push(...nodes);
        },
      };
      // The fake has no innerHTML or other HTML sink: the renderer could not use one.
      return node;
    },
    createTextNode(text: string) {
      return { tag: null, text, attrs: {}, children: [] };
    },
  };
  return { doc, created, attributes };
}

function textOf(nodes: readonly FakeNode[]): string {
  return nodes.map((n) => (n.tag === null ? (n.text ?? "") : textOf(n.children))).join("");
}

function find(nodes: readonly FakeNode[], tag: string): FakeNode[] {
  const out: FakeNode[] = [];
  const walk = (list: readonly FakeNode[]): void => {
    for (const n of list) {
      if (n.tag === tag) out.push(n);
      walk(n.children);
    }
  };
  walk(nodes);
  return out;
}

function render(source: string, mentions?: MarkdownMentions): { nodes: FakeNode[]; created: string[]; attributes: Array<[string, string, string]> } {
  const { doc, created, attributes } = fakeDocument();
  return { nodes: buildMarkdown(source, doc, mentions), created, attributes };
}

/** Asserts the renderer only built allowed tags and attributes, links only to safe targets. */
function assertSafe(source: string, mentions?: MarkdownMentions): FakeNode[] {
  const { nodes, created, attributes } = render(source, mentions);
  for (const tag of created) expect(MARKDOWN_TAGS.has(tag), `tag ${tag}`).toBe(true);
  for (const [tag, name, value] of attributes) {
    if (name === "href") {
      expect(tag).toBe("a");
      expect(safeHref(value)).toBe(value);
      expect(/^(https?:\/\/|mailto:)/i.test(value)).toBe(true);
    } else if (name === "rel") expect(value).toBe("noopener noreferrer nofollow");
    else if (name === "target") expect(value).toBe("_blank");
    else if (name === "start") expect(value).toMatch(/^\d+$/);
    // A table cell's alignment: a fixed value the stylesheet reads, on cells only.
    else if (name === "data-align") expect([["th", "td"].includes(tag), ["left", "center", "right"].includes(value)]).toEqual([true, true]);
    // A mention's span: a fixed class, a well-formed agent id and handle, nothing else.
    // Or an access link's span: a fixed class and a fixed title.
    else if (name === "class") expect([tag, ["mention", "unlinked"].includes(value)]).toEqual(["span", true]);
    else if (name === "data-agent") expect([tag, /^agt_[0-9A-Za-z]{1,64}$/.test(value)]).toEqual(["span", true]);
    // A handle, or one shaped like a board token, redacted (`@bat_…`).
    else if (name === "title") expect([tag, /^@[a-z0-9][a-z0-9._…-]{0,63}$/.test(value) || value === "Sign-in link removed"]).toEqual(["span", true]);
    else throw new Error(`unexpected attribute ${name}=${value}`);
  }
  return nodes;
}

const inline = (s: string): Inline[] => parseInline(s);

// ---- URL rule ------------------------------------------------------------------

describe("task reference redaction", () => {
  function resolved(source: string, title: string, mentions?: MarkdownMentions, available?: number, left = MAX_RENDER_NODES) {
    const blocks = parseMarkdown(source, mentions?.spans, mentions?.label);
    const { doc, created } = fakeDocument();
    const pass = taskRefPass<FakeNode>(blocks, (chip) => {
      const link = doc.createElement("a");
      link.append(doc.createTextNode(chip.text));
      return link;
    });
    pass.left = left;
    pass.compose((ref) => ({
      id: "tsk_one", board_id: "brd_board", board_slug: "web", number: Number(ref.split("#")[1]), kind: "task", title, status_category: "done",
    }), mentions?.label, available);
    const nodes = blocksDom(blocks, doc, mentions, pass);
    return { nodes, created, refs: pass.refs };
  }

  it("ends a prose token at code and link boundaries", () => {
    const source = "see web#4`/path`web#5 [a/b](https://example.org)web#6 web#7/path";
    const { nodes, refs } = resolved(source, "Title");
    expect(refs, "stop the URL scan at code and links").toEqual(["web#4", "web#5", "web#6"]);
    expect(find(nodes, "a").map((link) => textOf([link]))).toEqual(["web#4 Title", "web#5 Title", "a/b", "web#6 Title"]);
  });

  it("keeps hostile titles as text and leaves source links, escapes and mentions alone", () => {
    const source = "@bob [web#1](https://example.org) [web#2](javascript:bad) web\\#3 **web#4**";
    const mentions = { spans: [{ start: 0, end: 4, agent: BOB }], label: () => "@web#5" };
    const title = '<img src="x"> [web#6](javascript:bad)';
    expect(find(assertSafe(source, mentions), "a")).toHaveLength(1);
    const { nodes, created, refs } = resolved(source, title, mentions);
    expect(refs).toEqual(["web#4"]);
    expect(created.every((tag) => MARKDOWN_TAGS.has(tag))).toBe(true);
    const links = find(nodes, "a");
    expect(links.map((link) => textOf([link]))).toEqual(["web#1", `web#4 ${title}`]);
    expect(links.some((link) => find(link.children, "a").length)).toBe(false);
  });

  it("sweeps the joined title, adjacent code and mention label before drawing a link", () => {
    const tail = "q".repeat(52);
    const half = tail.slice(26);
    const source = "web#4\u200b@bob";
    const mentions = { spans: [{ start: 6, end: 10, agent: BOB }], label: () => half };
    for (const { nodes } of [
      resolved("web#4", `bat_${tail}`),
      resolved(`web#4\`\u200b${half}\``, `bat_${half}`),
      resolved(source, `bat_${half}`, mentions),
    ]) {
      expect(textOf(nodes).includes("bat_\u2026")).toBe(true);
      expect(textOf(nodes).includes(half)).toBe(false);
    }
  });

  it("keeps a link after 44000 bytes of escaped hashes", () => {
    const source = "\\#".repeat(22_000) + " web\\#4 [end](https://example.org)";
    for (const nodes of [render(source).nodes, resolved(source, "Title").nodes]) {
      expect(find(nodes, "a").length, "keep the final Markdown link").toBe(1);
      expect(textOf(nodes)).toBe("#".repeat(22_000) + " web#4 end");
      expect(nodes[0]?.children).toHaveLength(2);
    }
  });

  it("keeps one text leaf for 11000 unresolved references", () => {
    const source = "web#4 ".repeat(11_000) + "last words";
    const blocks = parseMarkdown(source);
    const paragraph = blocks[0];
    if (paragraph?.t !== "p") throw new Error("Expected a paragraph");
    const original = paragraph.c[0];
    expect(paragraph.c).toHaveLength(1);
    const pass = taskRefPass(blocks);
    expect(pass.refs).toEqual(["web#4"]);
    expect(pass.compose(() => undefined).size).toBe(0);
    expect(paragraph.c.length, "keep one prose leaf").toBe(1);
    expect(paragraph.c[0]).toBe(original);
    expect(inlineText(paragraph.c)).toBe(source);
    const { nodes } = resolved(source, "Title", undefined, 1);
    expect(nodes[0]?.children).toHaveLength(2);
    expect(nodes[0]?.children[1]?.text).toBe(source.slice(5));
  });

  it("links only the references that fit the node budget", () => {
    const source = "web#4 web#5 web#6";
    const { nodes } = resolved(source, "Title", undefined, 3, 1 + CHIP_NODES * 2 - 1);
    expect(find(nodes, "a").map((link) => textOf([link])), "apply the node budget to each link").toEqual(["web#4 Title"]);
    expect(textOf(nodes)).toBe("web#4 Title web#5 web#6");
    const exact = resolved(source, "Title", undefined, 3, 1 + CHIP_NODES);
    expect(textOf(exact.nodes)).toBe("web#4 Title web#5 web#6");
  });

  it("bounds the DOM even when the same reference repeats", () => {
    const { created, nodes } = resolved("web#4 ".repeat(12_000), "Title");
    expect(created.length).toBeLessThan(MAX_RENDER_NODES);
    expect(textOf(nodes).trimEnd().endsWith("web#4")).toBe(true);
  });

  it("uses only the links available to this document", () => {
    const { nodes } = resolved("web#4 web#4 web#4", "Title", undefined, 1);
    expect(find(nodes, "a"), "respect the panel limit").toHaveLength(1);
    expect(textOf(nodes)).toBe("web#4 Title web#4 web#4");
  });
});

describe("safeHref", () => {
  it("allows only http, https and mailto", () => {
    expect(safeHref("https://example.com/a?b=c#d")).toBe("https://example.com/a?b=c#d");
    expect(safeHref("HTTP://EXAMPLE.COM")).toBe("HTTP://EXAMPLE.COM");
    expect(safeHref("mailto:someone@example.com")).toBe("mailto:someone@example.com");
    expect(safeHref("  https://example.com  ")).toBe("https://example.com");
  });

  it("refuses scripts, data, other schemes, relative and obfuscated targets", () => {
    for (const bad of [
      "javascript:alert(1)",
      "JaVaScRiPt:alert(1)",
      " javascript:alert(1)",
      "java\tscript:alert(1)",
      "java\nscript:alert(1)",
      "javascript&#58;alert(1)",
      "vbscript:msgbox(1)",
      "data:text/html,<script>alert(1)</script>",
      "data:image/png;base64,AAAA",
      "file:///etc/passwd",
      "ftp://example.com",
      "//example.com",
      "/relative",
      "#fragment",
      "tsk_01ABC",
      "https://exa mple.com",
      "https://example.com/\u0000",
      "https://example.com/\u007f",
      "https:",
      "http://",
      "",
    ]) {
      expect(safeHref(bad) === null, safeLabel(bad)).toBe(true);
    }
  });
});

// A link carrying an access token to this daemon's origin
// would sign whoever clicks it in as the token's agent. It never becomes a
// link; the author's text stays as text. The values below are fake.
describe("safeHref: same-origin token links", () => {
  afterEach(() => vi.unstubAllGlobals());
  const page = (): void => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", protocol: "http:", hostname: "127.0.0.1", port: "4567" });
  };

  it("refuses this origin's URLs with token= in the fragment or the query, loopback aliases included", () => {
    page();
    for (const bad of [
      "http://127.0.0.1:4567/#token=fake-value",
      "http://127.0.0.1:4567#token=fake-value",
      "http://127.0.0.1:4567/#/b/web&token=fake-value",
      "http://127.0.0.1:4567/#/b/web?x=1&token=fake-value",
      "http://127.0.0.1:4567/?token=fake-value",
      "http://localhost:4567/#token=fake-value",
      "http://LOCALHOST:4567/#/b/web/i/3&token=fake-value",
      "http://[::1]:4567/#token=fake-value",
    ]) {
      expect(safeHref(bad) === null, safeLabel(bad)).toBe(true);
    }
  });

  it("refuses encoded keys and separators and entity separators (test run 74, A6)", () => {
    page();
    for (const bad of [
      "http://127.0.0.1:4567/#%74oken=fake-value",
      "http://127.0.0.1:4567/#/b/web&TOKEN=fake-value",
      "http://127.0.0.1:4567/#/b/web&amp;token=fake-value",
      "http://127.0.0.1:4567/#/b/web%26token=fake-value",
      "http://127.0.0.1:4567/#/b/web%3Ftoken=fake-value",
      "http://127.0.0.1:4567/?%74oken=fake-value",
    ]) {
      expect(safeHref(bad) === null, safeLabel(bad)).toBe(true);
    }
  });

  // Only origins the daemon answers for. Its Host allowlist
  // is `127.0.0.1:P`, `localhost:P` and `[::1]:P` over http (board-http's
  // `security_error`); anything else gets 421 and so cannot sign anyone in.
  it("refuses the daemon's Host allowlist on this port, and spellings `new URL` turns into one of them", () => {
    page();
    for (const bad of [
      "http://127.0.0.1:4567/#token=fake-value",
      "http://localhost:4567/#token=fake-value",
      "http://[::1]:4567/#token=fake-value",
      // Normalised by the URL parser (and so by the browser) to an allowed host.
      "http://127.0.0.1.:4567/#token=fake-value",
      "http://127.1:4567/#token=fake-value",
      "http://2130706433:4567/#token=fake-value",
      "http://0x7f.0.0.1:4567/#token=fake-value",
      "http://[0:0:0:0:0:0:0:1]:4567/#token=fake-value",
      "http://127.0.0.1:04567/#token=fake-value",
    ]) {
      expect(safeHref(bad) === null, safeLabel(bad)).toBe(true);
    }
  });

  it("refuses the page's own origin when it is the IPv6 listener", () => {
    vi.stubGlobal("location", { origin: "http://[::1]:4567", protocol: "http:", hostname: "[::1]", port: "4567" });
    expect(safeHref("http://[::1]:4567/#token=fake-value") === null, "this origin, IPv6").toBe(true);
    expect(safeHref("http://127.0.0.1:4567/#token=fake-value") === null, "the IPv4 alias").toBe(true);
  });

  it("keeps other links: this origin without a token, other origins, other ports, and hosts the daemon refuses", () => {
    page();
    for (const good of [
      "http://127.0.0.1:4567/#/b/web/i/3",
      "http://127.0.0.1:4567/#/b/tokens",
      "https://example.com/#token=fake-value",
      "https://example.com/?token=fake-value",
      "http://127.0.0.1:9999/#token=fake-value",
      // Another service on the loopback network, and Host spellings the daemon answers with 421.
      "http://127.0.0.2:4567/#token=fake-value",
      "http://0.0.0.0:4567/#token=fake-value",
      "http://localhost.:4567/#token=fake-value",
      "http://[::ffff:127.0.0.1]:4567/#token=fake-value",
      // A scheme the daemon does not serve.
      "https://127.0.0.1:4567/#token=fake-value",
      "https://localhost:4567/#token=fake-value",
    ]) {
      expect(safeHref(good), good).toBe(good);
    }
  });

  it("renders a same-origin token link in Markdown as text, and a cross-origin one as a link", () => {
    page();
    const links = (source: string): string[] => {
      const found: string[] = [];
      const walk = (inlines: Inline[]): void => {
        for (const inline of inlines) {
          if (inline.t === "link") found.push(inline.href);
          if ("c" in inline && Array.isArray(inline.c)) walk(inline.c as Inline[]);
        }
      };
      walk(parseInline(source));
      return found;
    };
    expect(links("[sign in](http://127.0.0.1:4567/#token=fake-value)")).toEqual([]);
    expect(links("<http://127.0.0.1:4567/#/b/web&token=fake-value>")).toEqual([]);
    expect(links("see http://localhost:4567/#token=fake-value now")).toEqual([]);
    expect(links("[root](/#token=fake-value) and [bare](#token=fake-value)")).toEqual([]);
    expect(links("[elsewhere](https://example.com/#token=fake-value)")).toEqual(["https://example.com/#token=fake-value"]);
  });
});

// An access link to this daemon is not a link, and its token
// is not shown either: not in a text node, an attribute or copied text. A
// labelled link shows its label; an autolink or a bare URL shows its
// destination with every token value replaced by `…`. The value is fake.
describe("access links to this daemon show no token", () => {
  afterEach(() => vi.unstubAllGlobals());
  const SECRET = "fake-value-123";

  const page = (): void => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", protocol: "http:", hostname: "127.0.0.1", port: "4567" });
  };
  /** Every text node and attribute value the renderer built, as one string. */
  const everything = (source: string): { text: string; all: string; anchors: number; marked: FakeNode[] } => {
    const nodes = assertSafe(source);
    const values: string[] = [];
    const walk = (list: readonly FakeNode[]): void => {
      for (const n of list) {
        values.push(n.text ?? "", ...Object.entries(n.attrs).flat());
        walk(n.children);
      }
    };
    walk(nodes);
    const marked = find(nodes, "span").filter((s) => s.attrs.class === "unlinked");
    return { text: textOf(nodes), all: values.join("\n"), anchors: find(nodes, "a").length, marked };
  };

  it("shows a labelled link's label, marked, and never its destination", () => {
    page();
    for (const [source, label] of [
      [`[sign in](http://127.0.0.1:4567/#token=${SECRET})`, "sign in"],
      [`[**bold** sign in](http://localhost:4567/#/b/web&token=${SECRET})`, "bold sign in"],
      [`![alt text](http://127.0.0.1:4567/?token=${SECRET})`, "alt text"],
      [`[sign in](<http://127.0.0.1:4567/#token=${SECRET}> "a title")`, "sign in"],
    ] as Array<[string, string]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.anchors, out.text === label], safeLabel(source)).toEqual([false, 0, true]);
      expect(JSON.stringify(out.marked.map((s) => [textOf(s.children), s.attrs.title])) === JSON.stringify([[label, "Sign-in link removed"]]), safeLabel(source)).toBe(true);
    }
  });

  it("shows an autolink's or a bare URL's destination with the token redacted", () => {
    page();
    for (const [source, shown] of [
      [`<http://127.0.0.1:4567/#token=${SECRET}>`, "http://127.0.0.1:4567/#token=…"],
      [`see http://127.0.0.1:4567/#/b/web&token=${SECRET} now`, "see http://127.0.0.1:4567/#/b/web&token=… now"],
      [`http://localhost:4567/?token=${SECRET}#/b/web`, "http://localhost:4567/?token=…#/b/web"],
      [`<http://[::1]:4567/#/b/web?x=1&token=${SECRET}&y=2>`, "http://[::1]:4567/#/b/web?x=1&token=…&y=2"],
      [`[](http://127.0.0.1:4567/#token=${SECRET})`, "http://127.0.0.1:4567/#token=…"],
    ] as Array<[string, string]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.anchors, out.text === shown], safeLabel(source)).toEqual([false, 0, true]);
      expect(out.marked.length, safeLabel(source)).toBe(1);
    }
  });

  it("redacts every spelling linkToken.ts finds, each value of several, and encoded values", () => {
    page();
    for (const [source, shown] of [
      [`<http://127.0.0.1:4567/#%74oken=${SECRET}>`, "http://127.0.0.1:4567/#%74oken=…"],
      [`<http://127.0.0.1:4567/#/b/web&TOKEN=${SECRET}>`, "http://127.0.0.1:4567/#/b/web&TOKEN=…"],
      [`<http://127.0.0.1:4567/#/b/web&amp;token=${SECRET}>`, "http://127.0.0.1:4567/#/b/web&amp;token=…"],
      [`<http://127.0.0.1:4567/#/b/web%26token=${SECRET}>`, "http://127.0.0.1:4567/#/b/web%26token=…"],
      [`<http://127.0.0.1:4567/#/b/web%3Ftoken=${SECRET}>`, "http://127.0.0.1:4567/#/b/web%3Ftoken=…"],
      [`<http://127.0.0.1:4567/?%74oken=${SECRET}>`, "http://127.0.0.1:4567/?%74oken=…"],
      [`<http://127.0.0.1:4567/?token=${SECRET}#token=${SECRET}&token=other-fake>`, "http://127.0.0.1:4567/?token=…#token=…&token=…"],
      [`<http://127.0.0.1:4567/#token=fake%2Dvalue%2D123>`, "http://127.0.0.1:4567/#token=…"],
    ] as Array<[string, string]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.all.includes("fake%2D"), out.all.includes("other-fake"), out.anchors, out.text === shown], safeLabel(source)).toEqual([false, false, false, 0, true]);
    }
  });

  it("redacts an access link the parser keeps as text: an IPv6 host in a destination or a bare URL", () => {
    page();
    for (const [source, shown] of [
      [`[sign in](http://[::1]:4567/#token=${SECRET})`, "[sign in](http://[::1]:4567/#token=…)"],
      [`see http://[::1]:4567/#/b/web&token=${SECRET} now`, "see http://[::1]:4567/#/b/web&token=… now"],
      [`http://127.0.0.1:4567/#token=${SECRET}\u0001`, "http://127.0.0.1:4567/#token=…\u0001"],
    ] as Array<[string, string]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.anchors, out.text === shown], safeLabel(source)).toEqual([false, 0, true]);
    }
  });

  // Only the value goes: it ends at the first character a token cannot hold
  // (`board` issues `bat_` and lowercase base32, and percent escapes are kept
  // in the value so an encoded one goes; a sentence's `.` stays).
  it("replaces only the token value: what follows it in the text stays", () => {
    page();
    for (const [source, shown] of [
      [`see (http://[::1]:4567/#token=${SECRET}), ok`, "see (http://[::1]:4567/#token=…), ok"],
      [`[x](http://[::1]:4567/#token=${SECRET}) and [y](http://[::1]:4567/#token=${SECRET}]`, "[x](http://[::1]:4567/#token=…) and [y](http://[::1]:4567/#token=…]"],
      [`"http://[::1]:4567/#token=${SECRET}" 'http://[::1]:4567/#token=${SECRET}'`, `"http://[::1]:4567/#token=…" 'http://[::1]:4567/#token=…'`],
      [`<http://127.0.0.1:4567/#token=bat_abc234xyz!more>`, "http://127.0.0.1:4567/#token=…!more"],
      [`<http://127.0.0.1:4567/#token=%zz${SECRET}>`, "http://127.0.0.1:4567/#token=…"],
      [`see http://[::1]:4567/#token=${SECRET}. Next`, "see http://[::1]:4567/#token=…. Next"],
      [`Open "/#token=${SECRET}" or '#/b/x&token=${SECRET}'`, `Open "/#token=…" or '#/b/x&token=…'`],
    ] as Array<[string, string]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.all.includes("bat_abc"), out.text === shown], safeLabel(source)).toEqual([false, false, true]);
    }
  });

  // Relative forms resolve against this page, so they are access links too.
  it("redacts relative access links: `/#token=`, `#token=`, `#/b/x&token=`, a protocol-relative host", () => {
    page();
    for (const [source, shown, marked] of [
      [`[root](/#token=${SECRET})`, "root", 1],
      [`[bare](#token=${SECRET})`, "bare", 1],
      [`[](#/b/web&token=${SECRET})`, "#/b/web&token=…", 1],
      [`[v4](//localhost:4567/#token=${SECRET})`, "v4", 1],
      [`see #/b/web&token=${SECRET} now`, "see #/b/web&token=… now", 1],
      [`see /#token=${SECRET}.`, "see /#token=….", 1],
      [`(#token=${SECRET})`, "(#token=…)", 1],
      [`#token=${SECRET}`, "#token=…", 1],
      [`/b/web/i/3?token=${SECRET}`, "/b/web/i/3?token=…", 1],
      [`**#token=${SECRET}**`, "#token=…", 1],
    ] as Array<[string, string, number]>) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.anchors, out.text === shown, out.marked.length], safeLabel(source)).toEqual([false, 0, true, marked]);
    }
  });

  it("keeps relative text that is not an access link, code, and links after a relative candidate", () => {
    page();
    for (const source of ["/usr/bin and #42 and a/#token=x-fake", "//example.com/#token=x-fake", "/\\example.com/#token=x-fake"]) {
      const out = everything(source);
      expect([out.text === source, out.marked.length], safeLabel(source)).toEqual([true, 0]);
    }
    // Code spans and blocks show no token either: one there is as much a
    // credential (the source is redacted before it is parsed).
    const code = everything(`\`#token=${SECRET}\`\n\n\`\`\`\n/#token=${SECRET}\n\`\`\``);
    expect([code.all.includes(SECRET), code.text.includes("#token=…")]).toEqual([false, true]);
    const after = everything("#x(https://example.com/) and (#y https://example.org/)");
    expect([after.anchors, after.marked.length]).toEqual([2, 0]);
  });

  // PR #90 review run 2: forms that escaped a value-only, parameter-by-parameter redaction.
  it("redacts glued URLs, path-relative and query-only references, and a token split by emphasis", () => {
    page();
    for (const source of [
      `http://127.0.0.1:4567/#token=${SECRET}http://127.0.0.1:4567/#token=${SECRET}`,
      `see ./#token=${SECRET} and ../#token=${SECRET} and ?token=${SECRET} now`,
      `[x](./#token=${SECRET})`,
      `http://[::1]:4567/#/b/x&token=${SECRET}_draft_more and _em http://[::1]:4567/#token=${SECRET} em_`,
    ]) {
      const out = everything(source);
      expect([out.all.includes(SECRET), out.anchors], safeLabel(source)).toEqual([false, 0]);
    }
  });

  // PR #90 review run 3: encoded keys and prefixes, adjacent links, non-URL targets.
  it("redacts an uppercase-encoded key and an encoded token prefix in a glued URL", () => {
    page();
    const token = `bat_${"b3".repeat(26)}`;
    const encoded = `%62at_${"b3".repeat(26)}`;
    const out = everything(`http://127.0.0.1:4567/#token=${SECRET}http://127.0.0.1:4567/#%54oKeN=${SECRET} and http://127.0.0.1:4567/#x=${encoded}`);
    expect([out.all.includes(SECRET), out.all.includes(token.slice(4)), out.all.includes(encoded)]).toEqual([false, false, false]);
  });

  it("leaves another site's link glued to an access link untouched", () => {
    page();
    const out = everything(`[a](http://127.0.0.1:4567/#token=${SECRET})[b](https://example.com/?token=keep-me)`);
    expect([out.all.includes(SECRET), out.anchors]).toEqual([false, 1]);
    expect(out.all.includes("https://example.com/?token=keep-me")).toBe(true);
  });

  it("redacts a board token in a target that is not a URL", () => {
    page();
    const token = `bat_${"c4".repeat(26)}`;
    expect([shownTarget(`note ${token}`).includes(token), shownTarget(`note ${token}`) === "note bat_…"]).toEqual([false, true]);
  });

  // PR #90 review run 4: encoded tokens, apostrophes, encoded separators,
  // and a relative destination glued after another site's link.
  it("redacts a board token in any percent-encoded spelling, and not a word that merely ends in bat_", () => {
    page();
    const tail = "d5".repeat(26);
    for (const source of [
      `[continue](https://idp.example.com/login?next=http%3A%2F%2F127.0.0.1%3A4567%2F%23token%3Dbat_${tail})`,
      `Authorization: Bearer%20bat_${tail}`,
      `x=ba%74%5F${tail} and y=%62at_${tail}`,
    ]) {
      const out = everything(source);
      expect(out.all.includes(tail), safeLabel(source)).toBe(false);
    }
    expect(everything(`combat_${tail}`).all.includes(tail)).toBe(true);
  });

  it("redacts every value across an apostrophe and across encoded separators", () => {
    page();
    for (const source of [
      `see /#/b/o'x&token=${SECRET}-one&token=${SECRET}-two now`,
      `http://127.0.0.1:4567/#token=${SECRET}-one%26token=${SECRET}-two and ?token=${SECRET}-three%3Ftoken=${SECRET}-four`,
    ]) {
      const out = everything(source);
      expect(out.all.includes(SECRET), safeLabel(source)).toBe(false);
    }
  });

  it("judges a relative destination glued after another site's link on its own", () => {
    page();
    const out = everything(`[a](https://example.com/x)[b](/#token=${SECRET})`);
    expect([out.all.includes(SECRET), out.anchors, out.all.includes("https://example.com/x")]).toEqual([false, 1, true]);
    // Plain text (an inbox body) goes through redactText alone.
    const plain = redactText(`see [a](https://example.com/x)[b](/#token=${SECRET}) now`);
    expect([plain.includes(SECRET), plain.includes("https://example.com/x)")]).toEqual([false, true]);
  });

  // PR #90's pre-merge gate: a second redaction pass after parsing, so
  // escapes and inline markup can't hide a token from the first pass.
  it("redacts a backslash-escaped token, in a sign-in link's text and in another site's link", () => {
    page();
    const tail = "f7".repeat(26);
    for (const source of [
      `see http://127.0.0.1:4567/#token=bat\\_${tail} now`,
      `[l](https://example.com/?a=bat\\_${tail}) and bat\\_${tail}`,
    ]) {
      const out = everything(source);
      expect([out.all.includes(tail), out.all.includes(tail.slice(0, 20))], safeLabel(source)).toEqual([false, false]);
    }
  });

  it("redacts a token split by emphasis or by inline code", () => {
    page();
    const tail = "g2".repeat(26);
    for (const source of [
      `bat_${tail.slice(0, 10)}**${tail.slice(10, 30)}**${tail.slice(30)}`,
      `bat_${tail.slice(0, 10)}\`${tail.slice(10, 30)}\`${tail.slice(30)}`,
      `see bat_${tail.slice(0, 10)}*${tail.slice(10, 30)}*${tail.slice(30)} now`,
    ]) {
      const out = everything(source);
      // Every fragment of the split token is gone, not only one of them.
      const left = [tail.slice(0, 10), tail.slice(10, 30), tail.slice(30)].filter((fragment) => out.all.includes(fragment));
      expect(left.length === 0, safeLabel(source)).toBe(true);
    }
  });

  it("redacts a token in a link's label and its href, and keeps no link with a token in its href", () => {
    page();
    const tail = "h3".repeat(26);
    const out = everything(`[bat\\_${tail}](https://example.com/?x=bat\\_${tail})`);
    // The escaped token is redacted before parsing (#106), as an unescaped
    // one is: the link to example.com stays, with no token in its href.
    expect([out.all.includes(tail), out.anchors]).toEqual([false, 1]);
  });

  it("keeps the value of a parameter that only ends in token (csrf_token=, mytoken=)", () => {
    page();
    const out = everything(`see http://127.0.0.1:4567/#token=${SECRET}&csrf_token=keep-one&mytoken=keep-two now`);
    expect([out.all.includes(SECRET), out.text.includes("csrf_token=keep-one"), out.text.includes("mytoken=keep-two")]).toEqual([false, true, true]);
  });

  // PR #90's gate (P2-5, P2-6): overlapping redactions merge and never
  // restore text; recognition and redaction come from one scanner.
  it("merges overlapping redactions, so a nested token never brings a suffix back", () => {
    page();
    const T = `bat_${"a".repeat(52)}`;
    const out = everything(`see http://127.0.0.1:4567/#token=${T}-${T}-${SECRET} now`);
    expect(out.all.includes(SECRET), "suffix after nested tokens").toBe(false);
    expect(out.all.includes("a".repeat(52)), "nested token body").toBe(false);
  });

  it("redacts exactly what the scanner recognises: an amp;-spelled key, and not a path segment", () => {
    page();
    const encodedKey = everything(`see http://127.0.0.1:4567/#%61mp%3Btoken=${SECRET} now`);
    expect(encodedKey.all.includes(SECRET), "amp;-spelled key").toBe(false);
    const path = everything(`see http://127.0.0.1:4567/docs/token=keep-me?token=${SECRET} now`);
    expect(path.all.includes(SECRET), "query value").toBe(false);
    expect(path.text.includes("/docs/token=keep-me?"), "path segment kept").toBe(true);
  });

  // A token in board's own format is a credential wherever it stands.
  it("redacts a bare board token anywhere, and only that format", () => {
    page();
    const token = `bat_${"a2".repeat(26)}`;
    const out = everything(`my token is ${token}, keep it safe; \`${token}\``);
    expect([out.all.includes(token), out.text.includes("bat_…")]).toEqual([false, true]);
    expect(everything("bat_short and bat_UPPERCASE stay").text).toBe("bat_short and bat_UPPERCASE stay");
  });

  it("redacts in every block that holds inline text, and inside an outer link's label", () => {
    page();
    const source = [
      `# head <http://127.0.0.1:4567/#token=${SECRET}>`,
      `> quoted http://127.0.0.1:4567/#token=${SECRET}`,
      `- item [x](http://127.0.0.1:4567/#token=${SECRET})`,
      "",
      "| a |",
      "|---|",
      `| <http://127.0.0.1:4567/#token=${SECRET}> |`,
      "",
      `[outer <http://127.0.0.1:4567/#token=${SECRET}>](https://example.com/)`,
    ].join("\n");
    const out = everything(source);
    expect(out.all.includes(SECRET)).toBe(false);
    expect(out.marked.length).toBe(5);
  });

  it("keeps links to other origins and text that is not an access link unchanged", () => {
    page();
    const other = everything(`[elsewhere](https://example.com/#token=${SECRET}) and http://127.0.0.2:4567/#token=${SECRET}`);
    expect([other.anchors, other.marked.length, other.all.includes(SECRET)]).toEqual([2, 0, true]);
    const plain = everything("[path](/b/web/i/3) and [js](javascript:alert(1))");
    expect([plain.text, plain.marked.length]).toEqual(["[path](/b/web/i/3) and [js](javascript:alert(1))", 0]);
  });
});

// ---- Raw HTML and unsafe links -------------------------------------------

describe("raw HTML and unsafe links render as text", () => {
  it("keeps <script> and other HTML as literal text", () => {
    const source = "<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n<b>bold?</b> <a href=\"javascript:alert(1)\">x</a>";
    const nodes = assertSafe(source);
    expect(find(nodes, "a")).toHaveLength(0);
    expect(textOf(nodes)).toContain("<script>alert(1)</script>");
    expect(textOf(nodes)).toContain("<img src=x onerror=alert(1)>");
    expect(textOf(nodes)).toContain('<b>bold?</b> <a href="javascript:alert(1)">x</a>');
  });

  it("keeps an HTML block and comments as text", () => {
    const nodes = assertSafe("<div>\n<iframe src=\"https://example.com\"></iframe>\n</div>\n<!-- hidden -->");
    expect(textOf(nodes)).toContain("<iframe src=\"https://example.com\"></iframe>");
    expect(textOf(nodes)).toContain("<!-- hidden -->");
  });

  it("shows javascript:, data: and vbscript: links as their source text", () => {
    for (const source of [
      "[click](javascript:alert(1))",
      "[click](JAVASCRIPT:alert(1))",
      "[click](  javascript:alert(1)  )",
      "[click](<javascript:alert(1)>)",
      "[click](data:text/html,hello)",
      "[click](vbscript:msgbox)",
      "[click](javascript&#58;alert)",
      "![img](javascript:alert(1))",
      "<javascript:alert(1)>",
      "<data:text/html,hi>",
      "<vbscript:x>",
    ]) {
      const nodes = assertSafe(source);
      expect(find(nodes, "a"), source).toHaveLength(0);
      expect(textOf(nodes), source).toBe(source);
    }
  });

  it("does not link a scheme hidden behind an escape", () => {
    const nodes = assertSafe("[x](java\\script:alert(1))");
    expect(find(nodes, "a")).toHaveLength(0);
  });

  it("links safe targets with fixed rel and target", () => {
    const { nodes, attributes } = render("[docs](https://example.com/docs) and <mailto:a@example.com> and <b@example.com>");
    const links = find(nodes, "a");
    expect(links.map((a) => a.attrs.href)).toEqual(["https://example.com/docs", "mailto:a@example.com", "mailto:b@example.com"]);
    expect(links.map((a) => textOf(a.children))).toEqual(["docs", "mailto:a@example.com", "b@example.com"]);
    expect(attributes.filter(([, name]) => name === "rel").every(([, , value]) => value === "noopener noreferrer nofollow")).toBe(true);
    expect(attributes.filter(([, name]) => name === "target").every(([, , value]) => value === "_blank")).toBe(true);
  });

  it("links bare http(s) URLs, without trailing punctuation", () => {
    const nodes = assertSafe("See https://example.com/a_(b). Or http://x.test, then.");
    expect(find(nodes, "a").map((a) => a.attrs.href)).toEqual(["https://example.com/a_(b)", "http://x.test"]);
    expect(textOf(nodes)).toBe("See https://example.com/a_(b). Or http://x.test, then.");
  });

  it("renders an image as a link to its target (no <img>), only when safe", () => {
    const nodes = assertSafe("![diagram](https://example.com/d.png)");
    expect(find(nodes, "a").map((a) => a.attrs.href)).toEqual(["https://example.com/d.png"]);
    expect(textOf(nodes)).toBe("diagram");
  });

  it("never nests links", () => {
    const nodes = assertSafe("[a [b](https://b.test) c](https://a.test)");
    const links = find(nodes, "a");
    // The outer brackets stay text; its bare URL is autolinked on its own.
    expect(links.map((a) => a.attrs.href)).toEqual(["https://b.test", "https://a.test"]);
    expect(links.every((a) => find(a.children, "a").length === 0)).toBe(true);
    expect(textOf(nodes)).toBe("[a b c](https://a.test)");
    const autolinked = assertSafe("[see https://inner.test](https://outer.test)");
    expect(find(autolinked, "a").map((a) => a.attrs.href)).toEqual(["https://outer.test"]);
    expect(find(find(autolinked, "a")[0]?.children ?? [], "a")).toHaveLength(0);
  });
});

// ---- Syntax ------------------------------------------------------------------

describe("block syntax", () => {
  it("parses headings, paragraphs, lists, quotes, rules and fences", () => {
    const blocks = parseMarkdown(
      "# Title #\n\nFirst line\nsecond line\n\n- one\n- two\n  - nested\n\n3. three\n4. four\n\n> quoted\n> more\n\n---\n\n```ts\nconst x = <b>1</b>;\n```\n",
    );
    expect(blocks.map((b) => b.t)).toEqual(["h", "p", "list", "list", "quote", "hr", "pre"]);
    const [h, p, ul, ol, quote, , pre] = blocks as [Block & { t: "h" }, Block & { t: "p" }, Block & { t: "list" }, Block & { t: "list" }, Block & { t: "quote" }, Block, Block & { t: "pre" }];
    expect(h.level).toBe(1);
    expect(inlineText(h.c)).toBe("Title");
    expect(inlineText(p.c)).toBe("First line\nsecond line");
    expect(ul.ordered).toBe(false);
    expect(ul.items).toHaveLength(2);
    expect(ul.items[1]?.map((b) => b.t)).toEqual(["p", "list"]);
    expect(ol).toMatchObject({ ordered: true, start: 3 });
    expect(quote.c.map((b) => b.t)).toEqual(["p"]);
    expect(pre).toEqual({ t: "pre", lang: "ts", v: "const x = <b>1</b>;" });
  });

  it("renders headings below the panel titles and keeps code as text", () => {
    const { nodes, created } = render("# A\n## B\n###### F\n\n```\n<script>x</script>\n```");
    expect(created.slice(0, 3)).toEqual(["h3", "h4", "h6"]);
    expect(textOf(find(nodes, "pre"))).toBe("<script>x</script>");
  });

  it("runs an unclosed fence to the end and an unclosed quote to its last line", () => {
    expect(parseMarkdown("```\ncode\nmore")).toEqual([{ t: "pre", v: "code\nmore" }]);
    expect(parseMarkdown("> a\nlazy").map((b) => b.t)).toEqual(["quote"]);
  });

  it("does not let an ordered list not starting at 1 interrupt a paragraph", () => {
    expect(parseMarkdown("In\n2026. it shipped").map((b) => b.t)).toEqual(["p"]);
  });

  it("caps block nesting", () => {
    const deep = parseMarkdown(">".repeat(200) + " deep");
    let depth = 0;
    let level: Block[] = deep;
    while (level[0]?.t === "quote") {
      depth += 1;
      level = level[0].c;
    }
    expect(depth).toBeLessThanOrEqual(8);
    const nodes = assertSafe("- ".repeat(300) + "x");
    expect(find(nodes, "ul").length).toBeLessThanOrEqual(8);
  });
});

describe("tables", () => {
  it("builds a table with a header, aligned columns and body rows", () => {
    const nodes = assertSafe("| Case | Result | Bytes |\n| :--- | :---: | ---: |\n| A1 | **pass** | 12 |\n| A2 | fail | 3 |");
    const [table] = find(nodes, "table");
    expect(table).toBeDefined();
    expect(find(nodes, "th").map((th) => [textOf([th]), th.attrs["data-align"]])).toEqual([["Case", "left"], ["Result", "center"], ["Bytes", "right"]]);
    expect(find(nodes, "tr")).toHaveLength(3);
    expect(find(nodes, "td").map((td) => textOf([td]))).toEqual(["A1", "pass", "12", "A2", "fail", "3"]);
    expect(find(nodes, "strong")).toHaveLength(1);
  });

  it("evens out rows to the header's width and keeps an escaped pipe in its cell", () => {
    const nodes = assertSafe("a | b\n--- | ---\n| only one |\nx \\| y | z | extra");
    expect(find(nodes, "td").map((td) => textOf([td]))).toEqual(["only one", "", "x | y", "z"]);
    expect(find(nodes, "th")[0]?.attrs["data-align"]).toBeUndefined();
  });

  it("interrupts a paragraph and ends at a blank line or a line without a pipe", () => {
    const blocks = parseMarkdown("Results:\n| a | b |\n|---|---|\n| 1 | 2 |\nnot a row\n\n| c |");
    expect(blocks.map((b) => b.t)).toEqual(["p", "table", "p", "p"]);
  });

  it("is not a table when the delimiter row's cells don't match the header, or it has no pipe", () => {
    expect(parseMarkdown("| a | b |\n|---|").map((b) => b.t)).toEqual(["p"]);
    expect(parseMarkdown("a\n---").map((b) => b.t)).toEqual(["p", "hr"]);
  });

  it("checks a delimiter row in linear time, even with a huge whitespace run", () => {
    // A backtracking delimiter pattern took seconds here (review run 1 of PR 75).
    const spaces = " ".repeat(256 * 1024);
    for (const source of [`a | b\n|${spaces}x`, `a | b\n| -${spaces}- | x`, `| a |\n|${spaces}`]) {
      const start = performance.now();
      parseMarkdown(source);
      expect(performance.now() - start).toBeLessThan(500);
    }
  });

  it("caps a table's cells; the rows past the cap stay paragraphs", () => {
    const columns = 50;
    const row = `|${" x |".repeat(columns)}`;
    const source = [row, `|${" --- |".repeat(columns)}`, ...Array.from({ length: 1000 }, () => row)].join("\n");
    const blocks = parseMarkdown(source);
    const table = blocks[0];
    expect(table?.t).toBe("table");
    if (table?.t !== "table") return;
    expect((table.rows.length + 1) * columns).toBeLessThanOrEqual(MAX_TABLE_CELLS);
    expect(blocks.length).toBeGreaterThan(1);
  });

  it("caps table cells across the whole document; later tables stay paragraphs", () => {
    const table = "| a | b | c | d |\n|---|---|---|---|\n" + "| 1 | 2 | 3 | 4 |\n".repeat(20);
    const blocks = parseMarkdown(Array.from({ length: 1000 }, () => table).join("\n"));
    const cells = blocks.reduce((sum, b) => sum + (b.t === "table" ? (b.rows.length + 1) * b.align.length : 0), 0);
    expect(cells).toBeLessThanOrEqual(MAX_TABLE_CELLS);
    expect(blocks.some((b) => b.t === "p")).toBe(true);
    // A new parse starts with the full budget again.
    expect(parseMarkdown(table)[0]?.t).toBe("table");
  });

  it("keeps HTML and unsafe links in cells as text", () => {
    const nodes = assertSafe("| x | y |\n|---|---|\n| <script>alert(1)</script> | [go](javascript:alert(1)) |\n| <img src=x onerror=alert(1)> | [ok](https://example.com) |");
    expect(textOf(nodes)).toContain("<script>alert(1)</script>");
    expect(textOf(nodes)).toContain("<img src=x onerror=alert(1)>");
    expect(find(nodes, "a").map((a) => a.attrs.href)).toEqual(["https://example.com"]);
  });
});

describe("inline syntax", () => {
  it("parses emphasis, strong, strike, code and escapes", () => {
    expect(inline("*em* _em_ **strong** __strong__ ~~del~~ `code`")).toEqual([
      { t: "em", c: [{ t: "text", v: "em" }] },
      { t: "text", v: " " },
      { t: "em", c: [{ t: "text", v: "em" }] },
      { t: "text", v: " " },
      { t: "strong", c: [{ t: "text", v: "strong" }] },
      { t: "text", v: " " },
      { t: "strong", c: [{ t: "text", v: "strong" }] },
      { t: "text", v: " " },
      { t: "del", c: [{ t: "text", v: "del" }] },
      { t: "text", v: " " },
      { t: "code", v: "code" },
    ]);
    expect(inline("\\*not em\\* \\<b>")).toEqual([{ t: "text", v: "*not em* <b>" }]);
    expect(inline("snake_case_name")).toEqual([{ t: "text", v: "snake_case_name" }]);
  });

  it("nests emphasis", () => {
    expect(inline("**bold *and em* bold**")).toEqual([
      { t: "strong", c: [{ t: "text", v: "bold " }, { t: "em", c: [{ t: "text", v: "and em" }] }, { t: "text", v: " bold" }] },
    ]);
    expect(inline("***both***")).toEqual([{ t: "em", c: [{ t: "strong", c: [{ t: "text", v: "both" }] }] }]);
    expect(inline("*a [link **b**](https://x.test) c*")).toEqual([
      {
        t: "em",
        c: [
          { t: "text", v: "a " },
          { t: "link", href: "https://x.test", c: [{ t: "text", v: "link " }, { t: "strong", c: [{ t: "text", v: "b" }] }] },
          { t: "text", v: " c" },
        ],
      },
    ]);
  });

  it("leaves unclosed constructs as text", () => {
    for (const source of ["*open", "**open", "_open", "~~open", "`open", "[open", "[text](http:x", "![alt", "<https://x.test", "a ] b", "[a]", "``a`"]) {
      const nodes = assertSafe(source);
      expect(textOf(nodes), source).toBe(source);
      expect(find(nodes, "a").length + find(nodes, "em").length + find(nodes, "strong").length + find(nodes, "code").length, source).toBe(0);
    }
  });

  it("autolinks the URL of an unclosed link, outside any link", () => {
    const nodes = assertSafe("[text](https://x.test");
    expect(textOf(nodes)).toBe("[text](https://x.test");
    expect(find(nodes, "a").map((a) => textOf(a.children))).toEqual(["https://x.test"]);
  });

  it("keeps code spans literal, including markup inside them", () => {
    expect(inline("`<b>*x*</b>` and ``a ` b``")).toEqual([
      { t: "code", v: "<b>*x*</b>" },
      { t: "text", v: " and " },
      { t: "code", v: "a ` b" },
    ]);
  });

  it("keeps line breaks and trims the spaces before them", () => {
    expect(inline("a   \nb\\\nc")).toEqual([{ t: "text", v: "a\nb\nc" }]);
  });

  it("caps inline nesting; deeper levels stay text", () => {
    const depth = 40;
    const source = `${"*a ".repeat(depth)}x${" a*".repeat(depth)}`;
    const parsed = inline(source);
    const measure = (list: readonly Inline[]): number =>
      Math.max(0, ...list.map((i) => (i.t === "text" || i.t === "code" || i.t === "mention" ? 0 : 1 + measure(i.c))));
    expect(measure(parsed)).toBeLessThanOrEqual(MAX_INLINE_DEPTH);
    expect(inlineText(parsed).replaceAll("*", "").replace(/\s+/g, " ")).toBe(`${"a ".repeat(depth)}x${" a".repeat(depth)}`.replace(/\s+/g, " "));
    const run = inline(`${"*".repeat(500)}x${"*".repeat(500)}`);
    expect(measure(run)).toBeLessThanOrEqual(MAX_INLINE_DEPTH);
    expect(inlineText(run)).toContain("x");
  });
});

// ---- Linear time -------------------------------------------------------------

describe("adversarial input stays linear", () => {
  // The attachment preview's first read (256 KiB); the gate on PR 75 asked for this size.
  const SIZE = 256 * 1024;
  const cases: Array<[string, (size: number) => string]> = [
    ["plain text", (size) => "a".repeat(size)],
    ["one long paragraph of lines", (size) => "abc\n".repeat(size / 4)],
    ["trailing spaces before breaks", (size) => ("x" + " ".repeat(200) + "\n").repeat(size / 202)],
    ["opening stars", (size) => "*a ".repeat(size / 3)],
    ["closing stars", (size) => "a* ".repeat(size / 3)],
    ["alternating delimiters", (size) => "_a *b ".repeat(size / 6) + "c_ d* ".repeat(size / 12)],
    ["star and underscore closers", (size) => "_a ".repeat(size / 6) + "x* y_ ".repeat(size / 12)],
    ["one star run", (size) => "*".repeat(size)],
    ["nested stars", (size) => "*a".repeat(size / 4) + "a*".repeat(size / 4)],
    ["brackets", (size) => "[".repeat(size)],
    ["closing brackets", (size) => "]".repeat(size)],
    ["bracket pairs", (size) => "[a](".repeat(size / 4)],
    ["failed links", (size) => "[x](javascript:".repeat(size / 15)],
    ["nested failed links", (size) => "[".repeat(size / 20) + "a" + "](javascript:x)".repeat(size / 20)],
    ["backticks", (size) => "`".repeat(size)],
    ["backtick runs", (size) => "` `` ``` ".repeat(size / 9)],
    ["angle brackets", (size) => "<a:".repeat(size / 3)],
    ["emails", (size) => "<a@b".repeat(size / 4)],
    ["bare URL candidates", (size) => "(http://".repeat(size / 8) + "\u0001"],
    ["bare URLs", (size) => "http://x.test ".repeat(size / 14)],
    ["escapes", (size) => "\\".repeat(size)],
    ["quotes", (size) => ">".repeat(size)],
    ["quote lines", (size) => "> a\n".repeat(size / 4)],
    ["list markers", (size) => "- ".repeat(size / 2)],
    ["nested list lines", (size) => Array.from({ length: size / 40 }, (_, i) => " ".repeat((i % 10) * 2) + "- item").join("\n")],
    ["fences", (size) => "```\n".repeat(size / 4)],
    ["hashes", (size) => "#".repeat(size)],
    ["rule-like lines", (size) => "- - - - - - - - - - x\n".repeat(size / 22)],
    ["tildes", (size) => "~~a ".repeat(size / 4)],
    // Unicode line separators end a line for `.` but not for splitLines (the gate on PR 75, Codex 1).
    ["a tilde fence run before U+2028", (size) => "~".repeat(size) + "\u2028x"],
    ["a backtick fence run before U+2029", (size) => "`".repeat(size) + "\u2029x"],
    ["list spacing before U+2028", (size) => "-" + " ".repeat(size) + "\u2028x"],
    ["ordered list spacing before U+2029", (size) => "1." + "\t".repeat(size) + "\u2029x"],
    ["rule-like markers before U+2028", (size) => "- ".repeat(size / 2) + "\u2028"],
    ["separators everywhere", (size) => "- a\u2028".repeat(size / 4)],
    // Tables.
    ["pipes", (size) => "|".repeat(size)],
    ["delimiter rows", (size) => "|-|\n".repeat(size / 4)],
    ["one table with many rows", (size) => "| a | b |\n|---|---|\n" + "| 1 | 2 |\n".repeat(size / 10)],
    ["escaped pipes", (size) => "\\|".repeat(size / 2)],
    // Dense inline markup in one cell and one paragraph (the gate on PR 75, Codex 2).
    ["dense emphasis in one table cell", (size) => "| x |\n|---|\n| " + "*a* ".repeat(size / 4) + "|"],
    ["dense emphasis in one paragraph", (size) => "*a* ".repeat(size / 4)],
  ];

  // Linear in work, never against a wall-clock limit
  // (2,119 ms against 2,000 ms on a loaded CI runner, #134).
  // Work: the steps the parser's and the redaction's loops count
  // (`workMeter.ts`) grow about 4x from a quarter of the size to the whole, and
  // a quadratic loop grows 16x. Time: printed for the same two sizes
  // (`linearTime`), never a pass or fail condition.
  it.each(cases)("%s (256 KiB) parses and renders in linear work", (_name, make) => {
    const steps = (size: number): number => {
      let nodes = 0;
      const count = countWork(() => {
        nodes = render(make(size)).nodes.length;
      });
      expect(nodes).toBeGreaterThan(0);
      return count;
    };
    const small = steps(SIZE / 4);
    const large = steps(SIZE);
    expect(small > 0 && large <= 5 * small, `steps ${small} -> ${large}`).toBe(true);
    // Scans: the characters its regular expressions and string scans examine grow the same way (up to 6 times: a
    // fixed part that does not scale makes a linear count grow a little over 4 times at this size; a quadratic one grows 16).
    const scans = (size: number): number => {
      const text = make(size);
      return countScans(() => void render(text));
    };
    const smallScans = scans(SIZE / 4);
    const largeScans = scans(SIZE);
    expect(largeScans <= 6 * smallScans + 64, `scans ${smallScans} -> ${largeScans}`).toBe(true);
    const time = linearTime((scale) => render(make((SIZE / 4) * scale)));
    console.info(`time ${time.small} -> ${time.large} ms`);
  }, LINEAR_TIMEOUT_MS);

  // The scan counter itself: a quadratic scan reads as quadratic, a linear one as linear, and it puts the built-ins back.
  it("counts a quadratic scan as quadratic and a linear one as linear", () => {
    const quadratic = (n: number): number => {
      const text = "a".repeat(n);
      return countScans(() => {
        for (let i = 0; i < n; i += 1) text.indexOf("b", i);
      });
    };
    const linear = (n: number): number => {
      const text = "a".repeat(n);
      return countScans(() => void (text.indexOf("b") + Number(/b/.test(text))));
    };
    expect(quadratic(8000) > 8 * quadratic(2000), "a quadratic scan grows about 16 times").toBe(true);
    expect(linear(8000) <= 5 * linear(2000), "a linear scan grows about 4 times").toBe(true);
  });

  it("puts the built-in methods back after a count, also when the run throws", () => {
    const before = [RegExp.prototype.exec, String.prototype.indexOf, String.prototype.includes, String.prototype.split];
    countScans(() => void "abc".indexOf("c"));
    expect(() => countScans(() => { throw new Error("x"); })).toThrow("x");
    expect([RegExp.prototype.exec, String.prototype.indexOf, String.prototype.includes, String.prototype.split]).toEqual(before);
  });

  // PR #90's gate (P2-4): many tokens split by markup, many glued access
  // links and many mentions between redactions stay linear (each piece is
  // rebuilt once; mention offsets are found by bisection).
  const stubPage = (): void => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", protocol: "http:", hostname: "127.0.0.1", port: "4567" });
  };
  const A = "a".repeat(26);
  // Linear growth asserted on loop steps (workMeter.ts),
  // not wall-clock: work at 4n is at most 5x work at n (a quadratic path,
  // like the edit-by-piece mapping and the per-mention edit scan #90
  // replaced, gives about 16x). Each size also leaves no token fragment.
  const linear = (label: string, make: (n: number) => string, left: readonly string[], n: number): void => {
    const steps = (k: number): number => {
      let text = "";
      const count = countWork(() => {
        text = textOf(render(make(k)).nodes);
      });
      expect(left.some((fragment) => text.includes(fragment)), `${label} at ${k}: nothing left`).toBe(false);
      return count;
    };
    const small = steps(n);
    const large = steps(4 * n);
    expect(small > 0 && large <= 5 * small, `${label}: steps ${small} -> ${large}`).toBe(true);
  };

  it("redacts many tokens split by markup in one paragraph in linear work", () => {
    stubPage();
    linear("split tokens", (k) => `bat_${A}**${A}** `.repeat(k), [A], Math.floor((2 * SIZE) / 64));
  });

  it("redacts many glued access links in one paragraph in linear work", () => {
    stubPage();
    linear("glued access links", (k) => "http://127.0.0.1:4567/#token=fake-xhttp://127.0.0.1:4567/#token=fake-y ".repeat(k), ["fake-x", "fake-y"], Math.floor((2 * SIZE) / 72));
  });

  // Many mentions between redactions, through buildMarkdown: offsets map
  // through every redaction by bisection, and each mention rendered still
  // reads its own name. Occurrences are built directly (ASCII, so bytes are
  // characters), not by the quadratic test helper.
  it("maps many mentions through many redactions in linear work (buildMarkdown)", () => {
    stubPage();
    const unit = "http://127.0.0.1:4567/#token=fake-z @bob ";
    const at = unit.indexOf("@");
    const steps = (count: number): number => {
      const mentioned = unit.repeat(count);
      const occurrences: MentionOccurrence[] = Array.from({ length: count }, (_, i) => ({ agent: BOB, start: i * unit.length + at, len: 4 }));
      let nodes: FakeNode[] = [];
      const work = countWork(() => {
        nodes = renderMentions(mentioned, occurrences);
      });
      const shown = mentionNodes(nodes);
      expect(shown.length > 0 && shown.every((n) => n.attrs["data-agent"] === "agt_bob1"), `every rendered mention is the agent's (${count})`).toBe(true);
      expect(textOf(nodes).includes("fake-z"), `no token left (${count})`).toBe(false);
      return work;
    };
    const n = Math.floor((2 * SIZE) / unit.length);
    const small = steps(n);
    const large = steps(4 * n);
    expect(small > 0 && large <= 5 * small, `mentions: steps ${small} -> ${large}`).toBe(true);
  });

  it("builds a bounded number of nodes, however dense the markup (the rest stays text)", () => {
    for (const source of ["*a* ".repeat(SIZE / 4), "| x |\n|---|\n| " + "*a* ".repeat(SIZE / 4) + "|", "`a` ".repeat(SIZE / 4) + "\n\n" + "x\n\n".repeat(SIZE / 3), "- *a*\n".repeat(SIZE / 6), "> - *a*\n".repeat(SIZE / 8), "| a | b |\n|---|---|\n" + "| *1* | 2 |\n".repeat(SIZE / 12)]) {
      const { created, nodes } = render(source);
      // A few over, for the elements open when the budget ran out (nesting is bounded).
      expect(created.length).toBeLessThanOrEqual(MAX_RENDER_NODES + 64);
      // Nothing is lost: the text past the budget is still there, as plain text.
      const letters = (s: string): number => s.replace(/[^a-z0-9]/g, "").length;
      expect(letters(textOf(nodes))).toBe(letters(source));
    }
  });

  // Deterministic, not wall-clock. The parser's and the
  // redaction's loop steps (workMeter.ts) grow linearly: 4x the input takes
  // about 4x the steps; a quadratic path would take about 16x.
  it("scales linearly: 4x the input takes at most 5x the loop steps", () => {
    const steps = (n: number): number => countWork(() => parseMarkdown("_a *b [c](javascript:x) `d ".repeat(n) + "e_ f* ]".repeat(n)));
    const small = steps(1000);
    const large = steps(4000);
    expect(small > 0 && large <= 5 * small, `steps ${small} -> ${large}`).toBe(true);
  });
});

// ---- Mentions (phase 15): typed nodes for exact text runs, never markup -------

const encoder = new TextEncoder();
const bytes = (text: string): number => encoder.encode(text).length;
const BOB: AgentRef = { id: "agt_bob1", name: "bob" };
const CAROL: AgentRef = { id: "agt_carol2", name: "carol.k" };

/** The daemon's occurrence of `agent` at the `nth` `@name` (any case) in `text`, in UTF-8 bytes. */
function occurrence(text: string, agent: AgentRef, nth = 0): MentionOccurrence {
  let at = -1;
  for (let k = 0; k <= nth; k += 1) at = text.toLowerCase().indexOf(`@${agent.name}`, at + 1);
  if (at < 0) throw new Error(`no @${agent.name} in ${text}`);
  return { agent, start: bytes(text.slice(0, at)), len: bytes(text.slice(at, at + agent.name.length + 1)) };
}

/** Renders `source` with `occurrences` as the panel does: spans checked, names from `names`. */
function renderMentions(source: string, occurrences: MentionOccurrence[], names: Record<string, string> = {}): FakeNode[] {
  // The renderer's own label: the display name with the handle, or the handle.
  const label = (agent: AgentRef): string => {
    const display = names[agent.id];
    return mentionLabel(agent, display === undefined ? undefined : { name: agent.name, display_name: display });
  };
  return assertSafe(source, { spans: mentionSpans(source, occurrences), label });
}

function mentionNodes(nodes: readonly FakeNode[]): FakeNode[] {
  return find(nodes, "span").filter((n) => n.attrs.class === "mention");
}

describe("mentions render as typed nodes, never markup", () => {
  it("converts UTF-8 byte offsets to string indexes as TextEncoder counts them", () => {
    const text = "aé€😀b";
    const indexes = byteOffsetsToIndexes(text, [0, 1, 3, 6, 10, 11, 2, 7, 99]);
    expect([...indexes].sort((a, b) => a[0] - b[0])).toEqual([[0, 0], [1, 1], [3, 2], [6, 3], [10, 5], [11, 6]]);
    // Inside a character, or past the end: no index.
    expect(indexes.has(2) || indexes.has(7) || indexes.has(99)).toBe(false);
    // A lone surrogate counts as U+FFFD (3 bytes), as TextEncoder writes it.
    expect(byteOffsetsToIndexes("\ud800x", [3]).get(3)).toBe(1);
  });

  // The source is redacted before it is parsed: a mention after a redacted
  // token still lands on its own name.
  // PR #90 review run 3: only the redacted values move, so a mention between
  // two of them in one URL run keeps its own text (shown as the URL's text,
  // never as a mention on other text), and one after the run keeps its name.
  it("maps mentions through value-level redactions: none lands on the wrong text", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
    const source = `see http://127.0.0.1:4567/#token=fake-value-111&for=@bob&token=fake-value-222 then @bob`;
    const nodes = renderMentions(source, [occurrence(source, BOB, 0), occurrence(source, BOB, 1)]);
    expect(mentionNodes(nodes).map((n) => [n.attrs["data-agent"], textOf([n])])).toEqual([["agt_bob1", "@bob"]]);
    expect([textOf(nodes).includes("fake-value"), textOf(nodes).includes("&for=@bob&token=…")]).toEqual([false, true]);
  });

  it("keeps a mention on its name after a redaction shortens the text before it", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
    const source = `http://127.0.0.1:4567/#token=fake-value-123456 then @bob here`;
    const nodes = renderMentions(source, [occurrence(source, BOB)]);
    const mentions = mentionNodes(nodes);
    expect(mentions.map((n) => [n.attrs["data-agent"], textOf([n])])).toEqual([["agt_bob1", "@bob"]]);
    expect(textOf(nodes).includes("fake-value-123456")).toBe(false);
  });

  it("renders a mention inside a table cell", () => {
    const source = "| who | what |\n|---|---|\n| @bob | ships it |";
    const nodes = renderMentions(source, [occurrence(source, BOB)], { agt_bob1: "Bob Builder" });
    const cell = find(nodes, "td")[0];
    expect(mentionNodes(cell ? [cell] : [])).toHaveLength(1);
    expect(textOf(cell ? [cell] : [])).toBe("Bob Builder (@bob)");
  });

  it("shows an escaped pipe in a cell's code span as a pipe", () => {
    const nodes = assertSafe("| cmd |\n|---|\n| `grep a \\| wc -l` |");
    expect(textOf(find(nodes, "code"))).toBe("grep a | wc -l");
  });

  it("renders a mention after an escaped pipe in the same cell", () => {
    const source = "| note |\n|---|\n| a \\| b @bob |";
    const nodes = renderMentions(source, [occurrence(source, BOB)]);
    const cell = find(nodes, "td")[0];
    expect(mentionNodes(cell ? [cell] : [])).toHaveLength(1);
    expect(textOf(cell ? [cell] : [])).toBe("a | b @bob");
  });

  it("renders a mention with the agent's current name, its id and handle as data", () => {
    const source = "ping @bob please";
    const nodes = renderMentions(source, [occurrence(source, BOB)], { agt_bob1: "Bob Builder" });
    const [mention] = mentionNodes(nodes);
    expect(mention?.attrs).toEqual({ class: "mention", "data-agent": "agt_bob1", title: "@bob" });
    // The display name with the handle: a display name cannot pass for someone else.
    expect(textOf([mention as FakeNode])).toBe("Bob Builder (@bob)");
    expect(textOf(nodes)).toBe("ping Bob Builder (@bob) please");
  });

  it("keeps a hostile display name and hostile text as text nodes", () => {
    const source = "<script>alert(1)</script> @bob <img src=x onerror=alert(1)>";
    const nodes = renderMentions(source, [occurrence(source, BOB)], { agt_bob1: '<img src=x onerror="alert(1)">' });
    const [mention] = mentionNodes(nodes);
    expect(mention?.children).toEqual([{ tag: null, text: '<img src=x onerror="alert(1)"> (@bob)', attrs: {}, children: [] }]);
    expect(find(nodes, "img")).toEqual([]);
    expect(find(nodes, "script")).toEqual([]);
  });

  it("drops a malformed id or handle from the attributes, and malformed occurrences entirely", () => {
    const source = "@bob";
    const hostile = { id: 'agt_x" onclick="alert(1)', name: "bob" };
    expect(mentionNodes(renderMentions(source, [{ agent: hostile, start: 0, len: 4 }]))).toEqual([]);
    expect(mentionNodes(renderMentions(source, [{ agent: { id: "agt_bob1", name: "Bob<x>" }, start: 0, len: 4 }]))).toEqual([]);
    for (const bad of [
      { agent: BOB, start: -1, len: 4 },
      { agent: BOB, start: 0, len: 3 },
      { agent: BOB, start: 0, len: 99 },
      { agent: BOB, start: 1.5, len: 4 },
      { agent: BOB, start: 40, len: 4 },
      { agent: BOB, start: 0, len: Number.NaN },
      { agent: null, start: 0, len: 4 },
      null,
    ]) {
      const nodes = renderMentions(source, [bad as unknown as MentionOccurrence]);
      expect(mentionNodes(nodes)).toEqual([]);
      expect(textOf(nodes)).toBe("@bob");
    }
  });

  it("renders a span that no longer reads as @name for its agent as plain text", () => {
    // The text changed under the offsets (a stale read), or the span names someone else.
    const stale = "hey @bobby and @alice";
    expect(mentionNodes(renderMentions(stale, [{ agent: BOB, start: 4, len: 4 }]))).toEqual([]);
    expect(mentionNodes(renderMentions(stale, [{ agent: BOB, start: 15, len: 4 }]))).toEqual([]);
    // Email-like: a letter before the `@`.
    expect(mentionNodes(renderMentions("mail a@bob now", [{ agent: BOB, start: 6, len: 4 }]))).toEqual([]);
    // Trailing `.` and `-` are not part of the name; other name characters are.
    expect(mentionNodes(renderMentions("thanks @bob.", [occurrence("thanks @bob.", BOB)]))).toHaveLength(1);
    expect(mentionNodes(renderMentions("thanks @bob.x", [{ agent: BOB, start: 7, len: 4 }]))).toEqual([]);
    // Overlapping occurrences: the first wins.
    const twice = "@bob";
    expect(mentionNodes(renderMentions(twice, [occurrence(twice, BOB), { agent: BOB, start: 0, len: 4 }]))).toHaveLength(1);
  });

  it("maps offsets through Unicode before the mention", () => {
    const source = "café 😀 naïve — @bob and @Carol.K";
    const nodes = renderMentions(source, [occurrence(source, BOB), occurrence(source, CAROL)]);
    expect(mentionNodes(nodes).map((n) => n.attrs["data-agent"])).toEqual(["agt_bob1", "agt_carol2"]);
    expect(textOf(nodes)).toBe("café 😀 naïve — @bob and @carol.k");
    // An offset one byte off, inside the emoji or the name, renders nothing.
    const off = occurrence(source, BOB);
    expect(mentionNodes(renderMentions(source, [{ ...off, start: off.start - 1 }]))).toEqual([]);
    expect(mentionNodes(renderMentions(source, [{ ...off, start: off.start + 1 }]))).toEqual([]);
  });

  it("maps offsets through CRLF and CR line ends and across blocks", () => {
    const source = "intro\r\n@bob first\r\n\r\n- item @carol.k\r> quoted @bob\r\n# Head @bob";
    const occ = [occurrence(source, BOB, 0), occurrence(source, CAROL), occurrence(source, BOB, 1), occurrence(source, BOB, 2)];
    const nodes = renderMentions(source, occ);
    expect(mentionNodes(nodes)).toHaveLength(4);
    expect(mentionNodes(find(nodes, "li"))).toHaveLength(1);
    expect(mentionNodes(find(nodes, "blockquote"))).toHaveLength(1);
    expect(mentionNodes(find(nodes, "h3"))).toHaveLength(1);
  });

  it("maps offsets through tabs (expanded leading tabs, tabs inside lines)", () => {
    const source = "\t@bob lead\n-\t@bob item\n  \t text\t@bob tail\n\t\t- nested\t@carol.k";
    const occ = [occurrence(source, BOB, 0), occurrence(source, BOB, 1), occurrence(source, BOB, 2), occurrence(source, CAROL)];
    const nodes = renderMentions(source, occ);
    expect(mentionNodes(nodes).map((n) => n.attrs["data-agent"])).toEqual(["agt_bob1", "agt_bob1", "agt_bob1", "agt_carol2"]);
  });

  it("never makes a mention inside link text, a link target, an autolink or a bare URL", () => {
    const cases = [
      "[@bob](https://example.com)",
      "[see *@bob*](https://example.com)",
      "![@bob](https://example.com/x.png)",
      "[x](https://example.com/@bob)",
      "<https://example.com/@bob>",
      "https://example.com/@bob",
      '[x](https://example.com "about @bob")',
    ];
    for (const source of cases) {
      const nodes = renderMentions(source, [occurrence(source, BOB)]);
      expect(mentionNodes(nodes), source).toEqual([]);
      for (const a of find(nodes, "a")) expect(find(a.children, "span"), source).toEqual([]);
    }
    // A failed link's text is its source text, mention included.
    const unsafe = "[@bob](javascript:alert(1))";
    const nodes = renderMentions(unsafe, [occurrence(unsafe, BOB)]);
    expect(mentionNodes(nodes)).toEqual([]);
    expect(textOf(nodes)).toBe(unsafe);
  });

  it("never makes a mention inside code, an escape or split by markup", () => {
    for (const source of ["`@bob`", "``a @bob b``", "```\n@bob\n```", "~~~\n@bob", "\\@bob", "@b**ob**"]) {
      const at = source.indexOf("@");
      const occ = { agent: BOB, start: bytes(source.slice(0, at)), len: 4 };
      expect(mentionNodes(renderMentions(source, [occ])), source).toEqual([]);
    }
  });

  it("keeps a mention inside emphasis, a heading, a list and a quote", () => {
    const source = "*hi @bob* and **@carol.k**";
    const nodes = renderMentions(source, [occurrence(source, BOB), occurrence(source, CAROL)]);
    expect(mentionNodes(find(nodes, "em"))).toHaveLength(1);
    expect(mentionNodes(find(nodes, "strong"))).toHaveLength(1);
  });

  it("changes nothing without mentions", () => {
    const { doc } = fakeDocument();
    const source = "a @bob b [x](https://e.com) `c`";
    expect(JSON.stringify(buildMarkdown(source, doc, undefined))).toBe(JSON.stringify(buildMarkdown(source, doc)));
    expect(parseMarkdown(source, [])).toEqual(parseMarkdown(source));
  });

  it("stays linear with many mentions", () => {
    const unit = "x @bob y [@bob](https://e.com) `@bob` ";
    const timed = (n: number): number => {
      const source = unit.repeat(n);
      const occ: MentionOccurrence[] = [];
      for (let i = 0; i < n; i += 1) occ.push({ agent: BOB, start: bytes(unit) * i + 2, len: 4 });
      const started = performance.now();
      const nodes = renderMentions(source, occ);
      const took = performance.now() - started;
      expect(mentionNodes(nodes)).toHaveLength(n);
      return took;
    };
    // 2000 units build about 18,000 nodes, under MAX_RENDER_NODES (past it mentions stay text).
    timed(200);
    const small = timed(500);
    const large = timed(2000);
    expect(large).toBeLessThan(Math.max(small, 2) * 16);
  });
});

// ---- mention labels, wrapped tokens, the editing projection ----
// Fake board-format tokens only; every assertion is a boolean with a label
// that holds no secret.

describe("mention labels show no token", () => {
  const TAIL = "k5".repeat(26);

  it("redacts a display name holding a board token, in the label and the title", () => {
    const source = "ping @bob please";
    // A namer that hands the display name over as written: the renderer itself must redact it.
    const label = (agent: AgentRef): string => (agent.id === BOB.id ? `Bob bat_${TAIL} (@bob)` : `@${agent.name}`);
    const nodes = assertSafe(source, { spans: mentionSpans(source, [occurrence(source, BOB)]), label });
    const [mention] = mentionNodes(nodes);
    const shown = textOf(mention ? [mention] : []);
    const attrs = Object.values(mention?.attrs ?? {}).join("\n");
    expect([shown.includes(TAIL), attrs.includes(TAIL), shown === "Bob bat_… (@bob)"], "mention label redacted").toEqual([false, false, true]);
  });

  it("redacts a token split by inline code right before a mention shown by its display name", () => {
    // Only the joined run holds the token whole; the label after it starts with a letter
    // (PR #106 review run 1): the source's `@` must keep the token's boundary.
    const label = (agent: AgentRef): string => (agent.id === BOB.id ? "Bob (@bob)" : `@${agent.name}`);
    const source = `bat_${TAIL.slice(0, 10)}\`${TAIL.slice(10)}\`@bob please`;
    const nodes = assertSafe(source, { spans: mentionSpans(source, [occurrence(source, BOB)]), label });
    const text = textOf(nodes);
    expect([mentionNodes(nodes).length, text.includes(TAIL.slice(0, 10)), text.includes(TAIL.slice(10))], "split token before the mention").toEqual([1, false, false]);
  });

  it("redacts a token that a code span and a display-name label join on the page", () => {
    // The code shows `bat_` and one half; the label (a display name) starts with the other half.
    // Joined as rendered, with nothing between them, they are one token (PR #106 gate).
    const label = (agent: AgentRef): string => (agent.id === BOB.id ? `${TAIL.slice(26)} (@bob)` : `@${agent.name}`);
    const source = `\`bat_${TAIL.slice(0, 26)}\`@bob please`;
    const nodes = assertSafe(source, { spans: mentionSpans(source, [occurrence(source, BOB)]), label });
    const text = textOf(nodes);
    expect([mentionNodes(nodes).length, text.includes(TAIL.slice(0, 26)), text.includes(TAIL.slice(26))], "code span and label joined").toEqual([1, false, false]);
  });

  it("redacts a token split between a mention's label and the next line", () => {
    // The label starts a token the next line finishes: whole only in the run joined with the label.
    const label = (): string => `@bat_${TAIL.slice(0, 30)}`;
    const source = `ping @bob\n${TAIL.slice(30)} please`;
    const nodes = assertSafe(source, { spans: mentionSpans(source, [occurrence(source, BOB)]), label });
    const text = textOf(nodes);
    expect([mentionNodes(nodes).length, text.includes(TAIL.slice(0, 30)), text.includes(TAIL.slice(30))], "label and text joined").toEqual([1, false, false]);
  });
});

describe("a token-shaped handle (PR #106 round 3)", () => {
  // `bat_` and 52 base32 characters is a valid handle: its mention renders as
  // a mention (its id as data), its label and title redacted, and a span
  // inside some other redacted value still renders nothing.
  const HANDLE = `bat_${"t7".repeat(26)}`;
  const SHAPED: AgentRef = { id: "agt_shaped1", name: HANDLE };

  it("renders the mention with its id, and the handle nowhere", () => {
    const source = `ping @${HANDLE} please`;
    const nodes = renderMentions(source, [occurrence(source, SHAPED)]);
    const [mention] = mentionNodes(nodes);
    const everything = JSON.stringify(nodes);
    expect(
      [mentionNodes(nodes).length, mention?.attrs["data-agent"], textOf(mention ? [mention] : []), mention?.attrs.title, everything.includes(HANDLE.slice(4))],
      "token-shaped mention",
    ).toEqual([1, "agt_shaped1", "@bat_…", "@bat_…", false]);
    expect(textOf(nodes), "the text around it").toBe("ping @bat_… please");
  });

  it("keeps a span only where it reads as that handle redacted, never one inside another redacted value", () => {
    const other = `bat_${"u2".repeat(26)}`;
    const source = `see ${other} and @${HANDLE}`;
    const real = source.lastIndexOf("@");
    // String-index spans straight to the parser: one inside the other token's value, one on the mention.
    const spans = [
      { start: 10, end: 10 + HANDLE.length + 1, agent: SHAPED },
      { start: real, end: real + HANDLE.length + 1, agent: SHAPED },
    ];
    const mentions: Inline[] = [];
    const walk = (list: readonly Inline[]): void => {
      for (const inline of list) {
        if (inline.t === "mention") mentions.push(inline);
        else if ("c" in inline) walk(inline.c);
      }
    };
    for (const block of parseMarkdown(source, spans)) if (block.t === "p") walk(block.c);
    expect([mentions.length, mentions[0]?.t === "mention" ? mentions[0].v : ""], "only the real span").toEqual([1, "@bat_…"]);
  });
});

describe("a structured wait's context link", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("is never a link that carries an access token or a board token; another site's link stays one", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
    const tail = "z5".repeat(26);
    expect(
      [
        contextHref("http://127.0.0.1:4567/#token=fake-value-321"),
        contextHref(`http://localhost:4567/#/b/web&token=bat_${tail}`),
        contextHref(`https://ci.example.com/run?auth=bat_${tail}`),
        // A tab inside the token: the URL parser drops it and joins the token.
        contextHref(`https://ci.example.com/run?auth=bat_${tail.slice(0, 20)}\t${tail.slice(20)}`),
      ].map((href) => href === null),
      "refused",
    ).toEqual([true, true, true, true]);
    expect(contextHref("https://example.com/spec#token=elsewhere"), "another site").toBe("https://example.com/spec#token=elsewhere");
  });
});

describe("a board token in generated Markdown shown as plain text", () => {
  // #110 escapes generated wait text as Markdown (`bat\_…`), and the waiting
  // chip's aria-label shows that text as written: the escape must not hide the token.
  it("redacts a token whose underscore is escaped, and keeps the prefix", () => {
    const tail = "g5".repeat(26);
    const out = redactText(`Waiting on @x: 1. bat\\_${tail} (recommended)`);
    expect([out.includes(tail), out.includes("bat\\_…"), out.endsWith(" (recommended)")], "escaped underscore").toEqual([false, true, true]);
  });
});

describe("board tokens wrapped across lines", () => {
  afterEach(() => vi.unstubAllGlobals());
  const TAIL = "m6".repeat(26);
  const A = TAIL.slice(0, 20);
  const B = TAIL.slice(20);
  /** Every text node and attribute value rendering `source` builds. */
  const shown = (source: string): string => {
    const values: string[] = [];
    const walk = (list: readonly FakeNode[]): void => {
      for (const n of list) {
        values.push(n.text ?? "", ...Object.entries(n.attrs).flat());
        walk(n.children);
      }
    };
    walk(assertSafe(source));
    return values.join("\n");
  };

  it("redacts a token split by a soft break, a backslash break or CRLF, rendered and as plain text", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
    const cases: Array<[string, string]> = [
      ["soft break", `see bat_${A}\n${B} now`],
      ["backslash break", `see bat_${A}\\\n${B} now`],
      ["CRLF", `see bat_${A}\r\n${B} now`],
      ["CR", `see bat_${A}\r${B} now`],
      ["break after the prefix", `see bat_\n${TAIL} now`],
      ["break inside the prefix", `see ba\nt_${TAIL} now`],
      ["two breaks", `see bat_${TAIL.slice(0, 10)}\n${TAIL.slice(10, 40)}\n${TAIL.slice(40)} now`],
      ["in a code block", `\`\`\`\nbat_${A}\n${B}\n\`\`\``],
      ["percent-encoded", `see %62at_${A}\n${B} now`],
    ];
    for (const [label, source] of cases) {
      const rendered = shown(source);
      const plain = redactText(source);
      expect([rendered.includes(A), rendered.includes(B), plain.includes(A), plain.includes(B)], label).toEqual([false, false, false, false]);
    }
    // Rendered Markdown only: the parser strips each line's prefix, so the
    // post-parse pass sees the paragraph's lines joined by its breaks.
    const markdownOnly: Array<[string, string]> = [
      ["a list item's continuation line", `- see bat_${A}\n  ${B} now`],
      ["a quote's next line", `> see bat_${A}\n> ${B} now`],
      ["a paragraph's indented continuation line", `see bat_${A}\n    ${B} now`],
    ];
    for (const [label, source] of markdownOnly) {
      const rendered = shown(source);
      expect([rendered.includes(A), rendered.includes(B)], label).toEqual([false, false]);
    }
  });

  it("never joins two blocks, or a token-length run and the next line's word, into a token", () => {
    const kept: Array<[string, string]> = [
      ["blank line", `bat_${A}\n\n${B}`],
      ["blank line, CRLF", `bat_${A}\r\n\r\n${B}`],
      ["list items", `- bat_${A}\n- ${B}`],
      ["a heading and a list", `# bat_${A}\n- ${B}`],
    ];
    for (const [label, source] of kept) {
      const rendered = shown(source);
      expect([rendered.includes(A), rendered.includes(B), redactText(source) === source], label).toEqual([true, true, true]);
    }
    // A whole token on one line, then a word on the next: only the token goes.
    const next = redactText(`bat_${TAIL}\nnext line`);
    expect([next.includes(TAIL), next === "bat_…\nnext line"], "whole token, then a line").toEqual([false, true]);
    // Too long once joined: not a token, so nothing goes.
    const long = `bat_${A}\n${B}xyz`;
    expect(redactText(long) === long, "a run longer than a token").toBe(true);
  });

  it("stays linear with many wrapped tokens and many near-misses", () => {
    // Work and time ratios, never a wall-clock limit. The
    // wrapped tokens are counted (one step for each token found); the
    // near-misses find none, so only time sees them.
    const wrapped = (scale: number): string => `bat_${A}\n${B} `.repeat(5_000 * scale);
    const misses = (scale: number): string => `bat_${"a\n".repeat(51)}9 `.repeat(1_000 * scale);
    const steps = (scale: number): number => {
      let out = "";
      const count = countWork(() => {
        out = redactText(wrapped(scale));
      });
      expect(out.includes(A), "the wrapped tokens are redacted").toBe(false);
      return count;
    };
    const small = steps(1);
    const large = steps(4);
    expect(small > 0 && large <= 5 * small, `steps ${small} -> ${large}`).toBe(true);
    const time = linearTime((scale) => {
      redactText(wrapped(scale));
      redactText(misses(scale));
    });
    console.info(`time ${time.small} -> ${time.large} ms`);
  }, LINEAR_TIMEOUT_MS);
});

describe("board tokens with invisible characters or quote syntax inside", () => {
  afterEach(() => vi.unstubAllGlobals());
  const TAIL = "m6".repeat(26);
  const A = TAIL.slice(0, 20);
  const B = TAIL.slice(20);
  /** The characters the redactor ignores inside a token (the #109 contract, rule 3). */
  const IGNORED = /[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu;
  /** What a reader reads: the text with every ignored character taken out. */
  const read = (text: string): string => text.replace(IGNORED, "");
  /** Every text node and attribute value rendering `source` builds. */
  const shown = (source: string): string => {
    const values: string[] = [];
    const walk = (list: readonly FakeNode[]): void => {
      for (const n of list) {
        values.push(n.text ?? "", ...Object.entries(n.attrs).flat());
        walk(n.children);
      }
    };
    walk(assertSafe(source));
    return values.join("\n");
  };
  /** `token` with `mark` after each of its characters. */
  const spread = (token: string, mark: string): string => [...token].join(mark);
  const leaks = (text: string): boolean => read(text).includes(A) || read(text).includes(B);

  it("redacts a token with invisible or format characters inside, rendered, as plain text, in a link and in the editing projection", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
    const token = `bat_${TAIL}`;
    const cases: Array<[string, string]> = [
      ["zero-width space between every character", `see ${spread(token, "\u200b")} now`],
      ["zero-width joiner and non-joiner", `see ${spread(token, "\u200c\u200d")} now`],
      ["a soft hyphen in the prefix", `see ba\u00adt_${TAIL} now`],
      ["a byte order mark after the underscore", `see bat_\ufeff${TAIL} now`],
      ["a word joiner and an invisible separator", `see bat_${A}\u2060\u2063${B} now`],
      ["bidi controls", `see \u202dbat_${A}\u202e${B}\u202c now`],
      ["a tag character", `see bat_${A}\u{e0041}${B} now`],
      ["a variation selector", `see bat_${A}\ufe0f${B} now`],
      ["a Hangul filler", `see bat_${A}\u3164${B} now`],
      ["a combining low line under every character", `see ${spread(token, "\u0332")}\u0332 now`],
      ["a combining enclosing circle", `see bat_${A}\u20dd${B} now`],
      ["invisible characters around a line break", `see bat_${A}\u200b\n\u200b${B} now`],
      ["an escaped underscore after a zero-width space", `see bat\u200b\\_${TAIL} now`],
      ["in a code span", `see \`${spread(token, "\u200b")}\` now`],
      ["in a code block", `\`\`\`\n${spread(token, "\u200b")}\n\`\`\``],
      // The parser keeps a reference as text, but the daemon reads `&#8203;` as a zero-width space.
      ["as a numeric reference the parser keeps as text", `see bat_${A}&#8203;${B} now`],
    ];
    for (const [label, source] of cases) {
      const plain = redactText(source);
      expect([leaks(shown(source)), leaks(plain), leaks(projectTokens(source).text)], label).toEqual([false, false, false]);
    }
    // In a link's destination and its text, percent-encoded or not.
    const links: Array<[string, string]> = [
      ["percent-encoded zero-width space in a destination", `[x](http://elsewhere.test/?q=bat_${A}%E2%80%8B${B})`],
      ["percent-encoded soft hyphen in a destination", `[x](http://elsewhere.test/?q=ba%C2%ADt_${TAIL})`],
      ["zero-width space in an access link's token", `[x](http://127.0.0.1:4567/?token=${spread(token, "\u200b")})`],
      ["zero-width space in a link's text", `[${spread(token, "\u200b")}](http://elsewhere.test/)`],
    ];
    for (const [label, source] of links) {
      const plain = redactText(source);
      expect([leaks(shown(source).replace(/%E2%80%8B|%C2%AD/gi, "")), leaks(plain.replace(/%E2%80%8B|%C2%AD/gi, ""))], label).toEqual([false, false]);
    }
    expect(read(shownTarget(`http://elsewhere.test/?q=bat_${A}%E2%80%8B${B}`)).includes(A), "shownTarget").toBe(false);
  });

  it("redacts a token wrapped onto a quote's next line or an indented line in plain text too", () => {
    const cases: Array<[string, string]> = [
      ["a quote's next line", `> see bat_${A}\n> ${B} now`],
      ["a nested quote's next line", `>> see bat_${A}\n> > ${B} now`],
      ["a quote marker with no space", `>see bat_${A}\n>${B} now`],
      ["a list item's indented continuation line", `- see bat_${A}\n  ${B} now`],
      ["an indented line", `see bat_${A}\n\t${B} now`],
      ["a quote line with a zero-width space after the marker", `> see bat_${A}\n>\u200b ${B} now`],
      ["a quote line, CRLF", `> see bat_${A}\r\n> ${B} now`],
      // Percent-encoded line starts are continuation syntax too (PR #148 review run 1).
      ["a quote line whose space is percent-encoded", `> see bat_${A}\n>%20${B} now`],
      ["a quote line whose tab is percent-encoded", `> see bat_${A}\n>%09${B} now`],
      ["a percent-encoded quote marker", `> see bat_${A}\n%3E ${B} now`],
      ["a percent-encoded quote marker and space", `> see bat_${A}\n%3E%20${B} now`],
      ["a percent-encoded indent", `see bat_${A}\n%20%20${B} now`],
    ];
    for (const [label, source] of cases) {
      expect([leaks(redactText(source)), leaks(shown(source)), leaks(markdownText(source))], label).toEqual([false, false, false]);
    }
    // Two blocks stay two (the #109 contract change: a list marker is not continuation syntax).
    const kept: Array<[string, string]> = [
      ["list items", `- bat_${A}\n- ${B}`],
      ["a blank quote line", `> bat_${A}\n>\n> ${B}`],
      ["a blank line with a zero-width space", `bat_${A}\n\u200b\n${B}`],
      ["ordered list items", `1. bat_${A}\n2. ${B}`],
    ];
    for (const [label, source] of kept) expect(redactText(source) === source, label).toBe(true);
  });

  it("changes no text without a token, keeps invisible characters outside a token, and still ends a token at one", () => {
    for (const text of ["a\u200bb", "bat_\u200b", `bat_${A}\u200b`, "> quote\n> lines", "100%\u200b", "%E2%80%8B", "%F4%90%80%80 and %ED%A0%80 and %C0%80"]) {
      expect(redactText(text), JSON.stringify(text)).toBe(text);
    }
    expect(redactText(`a\u200b bat_${TAIL} \u200bb`)).toBe("a\u200b bat_… \u200bb");
    // A zero-width character that ends a token still ends it, as before #109: the text is read both ways.
    expect(redactText(`bat_${TAIL}\u200bx`)).toBe("bat_…\u200bx");
    expect(redactText(`x\u200bbat_${TAIL}`)).toBe("x\u200bbat_…");
    // One inside and one at an edge, next to a letter: the left-out character still ends the token (PR #148 review run 1).
    for (const text of [`x\u200bbat_${A}\u200b${B}`, `bat_${A}\u200b${B}\u200bx`, `x\u200bbat_${A}\u200b${B}\u200by`, `x%E2%80%8Bbat_${A}%E2%80%8B${B}`, `%FF%E2%80%8Bbat_${TAIL}`, `bat_${A}%E0%82%AD${B}`, `x%F0%82%80%8Bbat_${A}%E2%80%8B${B}`, `bat_${A}\u200b${B}%E0%81%A1 now`, `> bat_${A}\n> ${B}%E0%80%B2 now`]) {
      expect(leaks(redactText(text)), JSON.stringify(text)).toBe(false);
    }
    // With no invisible character, a letter right before or after still makes the run no token, as before.
    for (const text of [`xbat_${TAIL}`, `bat_${TAIL}y`]) expect(redactText(text), text).toBe(text);
  });

  it("shows no token in a resolved thread's excerpt (threadExcerpt.ts, the #132 gate)", () => {
    const token = `bat_${TAIL}`;
    const cases: Array<[string, string]> = [
      ["zero-width space between every character", `see ${spread(token, "\u200b")} now`],
      ["a soft hyphen in the prefix", `see ba\u00adt_${TAIL} now`],
      ["one inside and one at an edge", `see x\u200bbat_${A}\u200b${B} now`],
      ["a percent-encoded quote line start", `> see bat_${A}\n>%20${B} now`],
    ];
    for (const [label, source] of cases) expect(leaks(resolvedExcerpt(source)), label).toBe(false);
  });

  it("hides a token at a markup boundary, around a break's blanks, with U+FFFC, or across U+2028 (the #148 gate)", () => {
    const half = "m6".repeat(13);
    // Codex 1: inline code or emphasis splits the token, with invisible characters in it and at its edge.
    const markup: Array<[string, string]> = [
      ["inline code", `see\`ba\u200bt_${half}\`\u200b${half}`],
      ["emphasis", `see**ba\u200bt_${half}**\u200b${half}`],
      // PR #164 review run 4: a piece that ends inside an invisible character's escape never takes the next piece's first letter.
      // The token is split by the markup too, so the source scan can't see it whole.
      ["an incomplete escape before a code span", `x%E2%80%8\`bat_${A}\`\u200b${B}`],
      ["an incomplete escape before strong text", `x%E2%80%8**bat_${A}**\u200b${B}`],
    ];
    for (const [label, source] of markup) expect([leaks(shown(source)), leaks(markdownText(source)), leaks(resolvedExcerpt(source))], label).toEqual([false, false, false]);
    // Opus F1 (blanks), F2 (U+FFFC) and F3 (U+2028, U+2029): plain text and rendered.
    const forms: Array<[string, string]> = [
      ["a blank before the break, in a quote", `> see bat_${A} \n> ${B} now`],
      ["two blanks before the break", `bat_${A}  \n${B}`],
      ["a tab before the break", `bat_${A}\t\n${B}`],
      ["a no-break space at the line start", `> bat_${A}\n>\u00a0${B}`],
      ["an em space at the line start", `bat_${A}\n\u2003${B}`],
      ["an ideographic space at the line start", `bat_${A}\n\u3000${B}`],
      ["U+FFFC in the prefix", `b\ufffcat_${TAIL}`],
      ["U+FFFC inside", `bat_${A}\ufffc${B}`],
      ["U+2028 inside", `bat_${A}\u2028${B}`],
      ["U+2029 inside", `bat_${A}\u2029${B}`],
      ["U+2028 onto a quote line", `> bat_${A}\u2028> ${B}`],
      ["two U+2028 (Chromium draws them as nothing)", `bat_${A}\u2028\u2028${B}`],
      ["a percent-encoded U+2028", `bat_${A}%E2%80%A8${B}`],
      ["a blank before U+2028 (a browser that breaks there hangs it)", `bat_${A} \u2028${B}`],
    ];
    for (const [label, source] of forms) expect([leaks(redactText(source)), leaks(shown(source)), leaks(markdownText(source))], label).toEqual([false, false, false]);
    // Still two blocks (a line of blanks is a blank line), and a letter next to a token in one piece still makes the run no token.
    for (const text of [`bat_${A} \n \n${B}`, `bat_${A}\n\u3000\n${B}`, `xbat_${TAIL}`]) expect(redactText(text), JSON.stringify(text)).toBe(text);
    // Opus F5 parity: `%25` is a `%` the page shows as written, never an escape with what follows.
    const percent = `ba%25E2%80%8Bt_${TAIL}`;
    expect(redactText(percent)).toBe(percent);
  });

  it("finds a token that overlaps an accepted one at a piece edge, and shows no part of either payload (the #164 gate, Codex)", () => {
    // The code span's `b` is the first token's 52nd character and the second token's first.
    const first = "q".repeat(51);
    const payload = "m6".repeat(26);
    const probe = `bat_${first}\u200b\`b\`at_${payload}`;
    /** Whether any 20 characters of either payload are in `text` (payload absence, not only token absence). */
    const part = (text: string): boolean => [first.slice(0, 20), first.slice(31), payload.slice(0, 20), payload.slice(32)].some((p) => read(text).includes(p));
    const rendered = shown(probe);
    const text = markdownText(probe);
    // The copy path redacts the selected page text again (copyRedaction.ts).
    const copied = redactText(text);
    expect([part(rendered), part(text), part(copied)], "rendered, markdownText, copy").toEqual([false, false, false]);
  });

  it("hides a token whose escapes or references need opposite readings, or that the page shows next to one as written", () => {
    /** Whether any 20 characters of `payload` are in `text` (payload absence, not only token absence). */
    const shows = (text: string, payload: string): boolean => {
      for (let k = 0; k + 20 <= payload.length; k += 1) if (read(text).includes(payload.slice(k, k + 20))) return true;
      return false;
    };
    const short = `${TAIL.slice(0, 51)}2`;
    // The #164 gate's forms (Opus Q3 and Q4): an escape that a piece ends
    // inside, read as written where the token starts, and a later split
    // escape decoded inside it. Then one with no piece edge: the last byte of
    // an encoded invisible character (`%D6%BA`) shows its `%` before `bat_`.
    // Then a token that an escape follows (Opus N1): its `%` ends the token.
    const cases: Array<[string, string, string]> = [
      ["form A: an incomplete escape, then a code span with a split escape", `x%E2%80%8\`ba%7\`4_${TAIL}`, TAIL],
      ["form B: an escape the code span starts inside, and a split invisible escape", `x%6\`bat_${TAIL.slice(0, 26)}%E2%8\`0%8B${TAIL.slice(26)}`, TAIL],
      ["an incomplete invisible escape, then a last character split out of an escape", `x%E2%80%8\`bat_${TAIL.slice(0, 51)}%3\`2`, short],
      ["an incomplete ASCII escape, then a last character split out of an escape", `%6\`bat_${TAIL.slice(0, 51)}%3\`2`, short],
      ["an encoded combining mark whose last byte shows before the token", `x%D6%bat_${TAIL.slice(0, 26)}%E2%80%8B${TAIL.slice(26)}`, TAIL],
      ["an escape of a letter right after the token", `bat_${TAIL}%41 now`, TAIL],
      // Opus S2: decoded across the edge, as before, so the code span shows no payload.
      ["an escape split before a code span", `ba%7\`4_${TAIL}\``, TAIL],
      // The same rule for references. A code span that starts
      // inside `&#xba` shows `ba` as written; a reference split later is decoded.
      ["a code span inside a hex reference, then a split reference for the t", `x&#x\`ba&#11\`6;_${TAIL}`, TAIL],
      ["a code span inside a hex reference, and a split named zero-width space", `x&#x\`bat_${TAIL.slice(0, 26)}&Zero\`WidthSpace;${TAIL.slice(26)}`, TAIL],
      ["a code span inside a hex reference, then a last character split out of a reference", `x&#x\`bat_${TAIL.slice(0, 51)}&#5\`0;`, short],
      ["a code span inside a hex reference, then a revealed reference split by it", `x&#x\`bat%26low\`bar%3B${TAIL}`, TAIL],
    ];
    for (const [label, source, payload] of cases) {
      const text = markdownText(source);
      // The copy path redacts the selected page text again (copyRedaction.ts).
      expect([shows(shown(source), payload), shows(text, payload), shows(redactText(text), payload), shows(resolvedExcerpt(source), payload)], `${label}: rendered, markdownText, copy, thread excerpt`).toEqual([false, false, false, false]);
    }
    // With no markup, as plain text shows them.
    for (const [label, source, payload] of cases.slice(4, 6)) expect(shows(redactText(source), payload), `${label}: plain text`).toBe(false);
    // A piece edge inside an escape that a reference completes: the escape pass
    // reads `%6` and the decoded `&#98;` as `%6b`, and the piece after the edge
    // reads `bat_…` (the redaction pass's own pieces, with no source pass).
    const nested = `x%6&#98;at_${TAIL}`;
    const removed = redactEdits(nested, new Set([3])).reduce((text, e) => text.slice(0, e.start) + "\u0000".repeat(e.removed) + text.slice(e.start + e.removed), nested);
    expect(shows(removed, TAIL), "a piece that starts with a reference inside an escape").toBe(false);
    // And an escape inside a reference: the revealed pass reads `&#x` and the decoded `%62` as `&#xba`.
    const revealed = `x&#x%62at_${TAIL}`;
    const hidden = redactEdits(revealed, new Set([4])).reduce((text, e) => text.slice(0, e.start) + "\u0000".repeat(e.removed) + text.slice(e.start + e.removed), revealed);
    expect(shows(hidden, TAIL), "a piece that starts with an escape inside a revealed reference").toBe(false);
  });

  it("hides a token next to a character that NFKC expands, and keeps the reference forms hidden", () => {
    /** Whether any 20 consecutive characters of `payload` are in `text` (payload absence). */
    const shows = (text: string, payload: string): boolean => {
      for (let k = 0; k + 20 <= payload.length; k += 1) if (read(text).includes(payload.slice(k, k + 20))) return true;
      return false;
    };
    const careOf = String.fromCodePoint(0x2105);
    const short = TAIL.slice(0, 51);
    // The U+2105 left edge (as written, and as two references), its right
    // edge, and two reference forms that the decoding layers read.
    const cases: Array<[string, string, string]> = [
      ["the U+2105 left edge, as written", `${careOf}bat%5F${TAIL}`, TAIL],
      ["the U+2105 left edge, as a named reference", `&incare;bat%5F${TAIL}`, TAIL],
      ["the U+2105 left edge, as a numeric reference", `&#x2105;bat%5F${TAIL}`, TAIL],
      ["the U+2105 right edge, as written", `bat_${TAIL}${careOf}`, TAIL],
      ["a named underscore, then an escaped letter after the body", `bat&lowbar;${TAIL}%63`, TAIL],
      ["51 characters, then a care-of reference", `bat_${short}&incare;`, short],
      ["a ligature before the token", `${String.fromCodePoint(0xfb01)}bat%5F${TAIL}`, TAIL],
      ["a ligature after the token", `bat_${TAIL}${String.fromCodePoint(0xfb01)}`, TAIL],
      ["a trade mark sign before the token", `${String.fromCodePoint(0x2122)}bat%5F${TAIL}`, TAIL],
    ];
    for (const [label, source, payload] of cases) {
      const text = markdownText(source);
      const blocks = parseMarkdown(source).map((block) => (block.t === "p" ? inlineText(block.c) : "")).join("\n");
      expect([shows(redactText(source), payload), shows(text, payload), shows(redactText(text), payload), shows(blocks, payload)], `${label}: plain, markdownText, copy, blocks`).toEqual([false, false, false, false]);
    }
  });

  it("reads the rendered text in the Markdown reading too", () => {
    /** Whether any 20 consecutive characters of `payload` are in `text` (payload absence). */
    const shows = (text: string, payload: string): boolean => {
      for (let k = 0; k + 20 <= payload.length; k += 1) if (read(text).includes(payload.slice(k, k + 20))) return true;
      return false;
    };
    // The parse removes the link syntax and keeps the escaped mark as text.
    const cases: Array<[string, string]> = [
      ["a mark run at a link label's edge", `[bat\\*](https://example.com)_${TAIL}`],
      ["a mark run at a code span's edge", `\`bat\`\\~_${TAIL}`],
      // A decoded mark at a piece edge.
      ["a decoded mark at a piece edge", `[bat](https://example.com)&#42;_${TAIL}`],
      // A try inside an escape, and a mark run at the next piece edge.
      ["a try inside an escape, then a mark run", `x%6[bat](https://example.com)*_${TAIL.slice(0, 20)}%71${TAIL.slice(21)}`],
      // A try at a long numeric reference (leading zeros).
      ["a try at a long numeric reference", `x%6[&#${"0".repeat(300)}98;at](https://example.com)_${TAIL}`],
      // The unscored G1: a try at a literal start, with an escape after it in the same construct.
      ["G1", `x%26#x[b](https://example.com)%61t_${TAIL}`],
    ];
    for (const [label, source] of cases) {
      const text = markdownText(source);
      expect.soft([shows(shown(source), TAIL), shows(text, TAIL), shows(redactText(text), TAIL)], `${label}: rendered, markdownText, copy`).toEqual([false, false, false]);
    }
  });

  it("builds an activity excerpt from the rendered text, redacted", () => {
    expect(markdownText("**bold** and `code`\n\n> quoted")).toBe("bold and code\nquoted");
    expect(leaks(markdownText(`> see ${spread(`bat_${TAIL}`, "\u200b")}`))).toBe(false);
  });

  it("stays linear in work with many invisible characters and many quote lines", () => {
    const shapes: Array<[string, (n: number) => string]> = [
      ["zero-width spaces", (n) => "b\u200ba\u200bt\u200b_\u200b".repeat(n)],
      ["combining marks", (n) => "bat_m\u0332".repeat(n)],
      ["percent-encoded zero-width spaces", (n) => "ba%E2%80%8Bt_".repeat(n)],
      ["quote lines", (n) => `bat_${A}\n> `.repeat(n)],
      ["nested quote markers", (n) => `bat_\n${"> ".repeat(n)}`],
      // The #148 gate: blank runs held back and dropped or put in, and blanks skipped at line starts.
      ["blank runs", (n) => `bat_m6${" ".repeat(20)}`.repeat(n)],
      ["blanks before breaks", (n) => "bat_m6   \n".repeat(n)],
      ["Unicode blanks at line starts", (n) => `\n${"\u3000".repeat(10)}bat_m6`.repeat(n)],
      // References, escapes and Markdown marks, each decoded or left out once.
      ["references", (n) => "bat&lowbar;&#97;&#x62;&amp;lowbar;&UnderBar;&eacute;".repeat(n)],
      ["references without a semicolon", (n) => "ba&#116&amp&shy&lt".repeat(n)],
      ["long numeric references", (n) => `bat_&#${"0".repeat(40)}97;`.repeat(n)],
      ["escapes", (n) => "ba%74%5F%E2%80%8B%EF%BD%82%26lowbar%3B".repeat(n)],
      ["overlong escapes", (n) => "bat_%C1%A1%E0%80%8B%F0%82%80%8B".repeat(n)],
      ["marks", (n) => "b*a_t~`_\\_\\\\_\\*".repeat(n)],
      ["marks between token characters", (n) => `bat*_${"q7*".repeat(20)}`.repeat(n)],
      // The #164 gate (Codex): each code span's `b` ends one token and starts the next.
      ["the overlap chain", (n) => `bat_${`${"q".repeat(51)}\u200b\`b\`at_`.repeat(n)}${"q".repeat(52)}`],
      // A try from each escape that a piece edge falls inside, and from each encoded invisible character's last byte.
      ["escapes split at piece edges", (n) => `x%6\`bat_${"m6".repeat(25)}m%3\`2 `.repeat(n)],
      ["encoded invisible characters before bat_", (n) => "x%D6%bat_m6 ".repeat(n)],
    ];
    for (const [label, make] of shapes) {
      const steps = (n: number): number => countWork(() => void parseMarkdown(make(n)));
      const small = steps(2_000);
      const large = steps(8_000);
      expect(small > 0 && large <= 5 * small, `${label}: steps ${small} -> ${large}`).toBe(true);
    }
  }, LINEAR_TIMEOUT_MS);
});

describe("a resolved thread's excerpt shows no token (PR #132 review run 1)", () => {
  // The collapsed line shows the root's first line with its marks removed:
  // removing a mark must not glue a token to a letter (the boundary that
  // finds it), and a token wrapped onto the next line must not show its first part.
  const TAIL = "q7".repeat(26);
  const A = TAIL.slice(0, 30);
  const B = TAIL.slice(30);
  it("redacts a token in emphasis or code ticks next to a letter, and a wrapped token", () => {
    const cases: Array<[string, string]> = [
      ["emphasis, no space", `see**bat_${TAIL}**`],
      ["code ticks, then a letter", `\`bat_${TAIL}\`s are tokens`],
      ["wrapped onto the next line", `see bat_${A}\n${B} now`],
      ["marks inside the token", `see bat_${A}**${B}** now`],
      // Review run 2: a token wrapped onto a Markdown continuation line.
      ["wrapped across quote lines", `> see bat_${A}\n> ${B} now`],
      ["wrapped onto a list continuation", `- see bat_${A}\n  ${B} now`],
      ["wrapped on indented lines", `    bat_${A}\n    ${B}`],
      ["51 characters on a quote line", `> bat_${TAIL.slice(0, 51)}\n> ${TAIL.slice(51)}`],
    ];
    for (const [label, source] of cases) {
      const out = resolvedExcerpt(source);
      expect([out.includes(A), out.includes(B), out.includes("bat_…")], `${label}: ${safeLabel(out)}`).toEqual([false, false, true]);
    }
    expect(resolvedExcerpt("## **Plan:** ship `it`\nmore"), "marks still removed").toBe("Plan: ship it");
    // Review run 3: single-mark emphasis inside a token, and a percent-encoded
    // prefix with its last character in emphasis on the next line. The
    // excerpt comes from the parsed, redacted text, as the renderer's does.
    const leaks: Array<[string, string]> = [
      ["single star after 7 characters", `see bat_${TAIL.slice(0, 3)}*${TAIL.slice(3)}* now`],
      ["single underscore after 7 characters", `see bat_${TAIL.slice(0, 3)}_${TAIL.slice(3)}_ now`],
      ["percent-encoded prefix, last character in emphasis", `see bat%5F${TAIL.slice(0, 51)}\n**${TAIL.slice(51)}**`],
    ];
    for (const [label, source] of leaks) {
      const out = resolvedExcerpt(source);
      expect([out.includes(A), out.includes(B), out.includes(TAIL.slice(3, 40))], `${label}: ${safeLabel(out)}`).toEqual([false, false, false]);
    }
  });
});

describe("the editing projection", () => {
  afterEach(() => vi.unstubAllGlobals());
  const T1 = `bat_${"p2".repeat(26)}`;
  const T2 = `bat_${"q3".repeat(26)}`;
  const BODY = (t: string): string => t.slice(4);
  const RAW = `Use ${T1} for the CI.\nOr sign in: http://127.0.0.1:4567/#token=fake-value-777 then ${T2}.`;
  const page = (): void => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", hostname: "127.0.0.1", port: "4567", protocol: "http:" });
  };

  it("shows each token as a labelled marker, and an untouched save restores the text exactly", () => {
    page();
    const shown = projectTokens(RAW);
    const holds = [BODY(T1), BODY(T2), "fake-value-777"].some((secret) => shown.text.includes(secret));
    expect([holds, shown.hidden], "projection hides every token").toEqual([false, 3]);
    expect([tokenMarker(1), tokenMarker(2), tokenMarker(3)].every((m) => shown.text.includes(m)), "markers 1-3 shown").toBe(true);
    expect([shown.text.includes("bat_‹token hidden 1›"), shown.text.includes("#token=‹token hidden 2›")], "prefix and key kept").toEqual([true, true]);
    expect(shown.restore(shown.text) === RAW, "untouched round trip").toBe(true);
    expect(hiddenNote(shown.hidden), "note wording").toBe("3 sign-in tokens are hidden while you edit; they're kept unless you delete their markers.");
    expect(hiddenNote(1)).toBe("1 sign-in token is hidden while you edit; it's kept unless you delete its marker.");
  });

  it("drops a deleted marker's token, keeps an edited or duplicated marker as typed, and keeps typed text", () => {
    page();
    const shown = projectTokens(RAW);
    const deleted = shown.restore(shown.text.replace(tokenMarker(1), ""));
    expect([deleted.includes(BODY(T1)), deleted.includes(BODY(T2)), deleted.includes("fake-value-777")], "deleted marker").toEqual([false, true, true]);
    const edited = shown.restore(shown.text.replace(tokenMarker(3), "‹token hidden 3 ›"));
    expect([edited.includes(BODY(T2)), edited.includes("‹token hidden 3 ›")], "edited marker").toEqual([false, true]);
    const duplicated = shown.restore(`${shown.text} ${tokenMarker(1)}`);
    expect([duplicated.split(BODY(T1)).length - 1, duplicated.endsWith(` ${tokenMarker(1)}`)], "duplicate marker").toEqual([1, true]);
    const typed = shown.restore(`${shown.text} and mine: ${T2}`);
    expect([typed.endsWith(`and mine: ${T2}`), typed.split(BODY(T2)).length - 1], "typed token kept").toEqual([true, 2]);
  });

  it("never mistakes a literal marker an agent wrote for a hidden token", () => {
    const raw = `${tokenMarker(1)} is literal; the token is ${T1}`;
    const shown = projectTokens(raw);
    expect([shown.text.includes(BODY(T1)), shown.text.includes(`bat_${tokenMarker(2)}`), shown.restore(shown.text) === raw], "literal marker").toEqual([false, true, true]);
    const nothing = projectTokens("no tokens here");
    expect([nothing.hidden, nothing.text, nothing.restore("edited")], "nothing hidden").toEqual([0, "no tokens here", "edited"]);
  });
});

describe("generated structured wait text", () => {
  it("keeps generated headers and labels literal", () => {
    // Same bytes pinned by board-core wait::tests::generated_wait_segments_are_literal_markdown.
    const answer = "### \\`code\\` \\*em\\* \\@name\nSelected: \\[open\\]\\(https\\:\\/\\/attacker\\.test\\), \\!\\[x\\]\\(https\\:\\/\\/t\\.test\\/p\\.png\\), \\`code\\`, \\*em\\* \\*\\*strong\\*\\* \\~\\~del\\~\\~, \\<https\\:\\/\\/auto\\.test\\>, https\\:\\/\\/bare\\.test, \\@name \\\\\\@name, \\# h \\- x";
    const blocks = parseMarkdown(answer);
    expect(blocks.map((block) => block.t)).toEqual(["h", "p"]);
    for (const block of blocks) {
      if (block.t !== "h" && block.t !== "p") throw new Error("unexpected block");
      // No link, unlinked, code, em, strong, del or mention inline.
      expect(block.c.every((inline) => inline.t === "text")).toBe(true);
    }
    const nodes = render(answer).nodes;
    expect(textOf(nodes)).toBe("`code` *em* @name" +
      "Selected: [open](https://attacker.test), ![x](https://t.test/p.png), `code`, *em* **strong** ~~del~~, <https://auto.test>, https://bare.test, @name \\@name, # h - x");
  });
});

describe("the shared token vectors", () => {
  // crates/board-core/tests/vectors/token-shape.json: the daemon's matcher
  // (board_core::secret::holds_token) runs the same cases. The web runs each
  // case whose `applies` names it (absent: both sides), in its reading:
  // `plain` in the plain text (`redactText`), `markdown` in the rendered text
  // (`markdownText`), `both` (or none) in either. A case is built from its
  // `steps` as the file's `builder` note says (`buildVector`). The exact
  // reading: a case that expects a token is hidden, and one that expects
  // none is not.
  interface TokenCase {
    name: string;
    text?: string;
    steps?: VectorStep[];
    sha256?: string;
    expect: boolean;
    applies?: string[];
    reading?: string;
  }
  const all = (JSON.parse(tokenShape) as { cases: TokenCase[] }).cases;
  const cases = all.filter((c) => (c.applies ?? ["daemon", "web"]).includes("web"));
  /** A case's text: as written, or built from its steps (a case with neither fails, named). */
  const caseText = (c: TokenCase): string => c.text ?? (c.steps ? buildVector(c.steps, c.name) : `${c.name}: no text and no steps`);
  // A redaction leaves a `…` that the text did not have.
  const plain = (text: string): boolean => redactText(text) !== text;
  // The page as rendered (its blocks apart), not `markdownText`, which joins
  // blocks with one line break and is scanned again for that (G2-5).
  const rendered = (text: string): boolean => textOf(render(text).nodes).split("…").length > text.split("…").length;

  it("fails a case with an unknown step, mode, form, option or order, by name", () => {
    for (const steps of [[["shuffle"]], [["text", "x"], ["case", "title"]], [["text", "x"], ["encode", "base64"]], [["text", "x"], ["encode", "hex", { width: 4 }]], [["text", "x"], ["layer", "twice"]]]) {
      expect(() => buildVector(steps, "a sample case")).toThrow(/^token vectors: a sample case: /);
    }
  });

  it("builds each step-built case to the text its sha256 names", async () => {
    const built = all.filter((c) => c.steps !== undefined);
    expect(built.length).toBeGreaterThan(0);
    const wrong: string[] = [];
    for (const c of built) {
      if (c.text !== undefined || c.sha256 === undefined) wrong.push(`${c.name}: steps need sha256 and no text`);
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(buildVector(c.steps as VectorStep[], c.name)));
      const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, "0")).join("");
      if (hex !== c.sha256) wrong.push(c.name);
    }
    // Names only: a case's text can hold a token.
    expect(wrong).toEqual([]);
  });

  it("agrees with every case", () => {
    expect(cases.length).toBeGreaterThanOrEqual(160);
    for (const c of all) if (c.text === undefined && c.steps === undefined) throw new Error(`token vectors: ${c.name}: no text and no steps`);
    const disagree = cases
      .filter((c) => {
        const text = caseText(c);
        const reading = c.reading ?? "both";
        const holds = reading === "plain" ? plain(text) : reading === "markdown" ? rendered(text) : plain(text) || rendered(text);
        return holds !== c.expect;
      })
      .map((c) => c.name);
    // Names only: a case's text can hold a token.
    expect(disagree).toEqual([]);
  });
});

describe("encoded inputs that are a token under no reading", () => {
  // Control rows next to the shared vectors: no decoding order reads these
  // inputs as a token, so the daemon may store them. No web surface may show
  // token-shaped text for them either. The body is built at run time.
  const ALPHABET = "abcdefghijklmnopqrstuvwxyz234567";
  const bodyOf = (seed: number): string => {
    let s = seed;
    let out = "";
    for (let i = 0; i < 52; i++) {
      s = (s * 1103515245 + 12345) >>> 0;
      out += ALPHABET[(s >>> 16) % 32];
    }
    return out;
  };
  const amp = "&";
  const inputs: Array<(body: string) => string> = [
    (b) => `%63bat${amp}lowbar;${b}`,
    (b) => `%39bat${amp}#95;${b}`,
    (b) => `%2bat${amp}lowbar;${b}`,
    (b) => `${amp}#x2bat%5F${b}`,
    (b) => `bat%26lowbar%3B${b}${amp}#57;`,
    (b) => `bat%5F${b}%39`,
    (b) => `bat${amp}lowbar;${b}${amp}#57;`,
    (b) => `bat%255F${b}`,
    (b) => `%26%2357%3B%26%2bat%5F${b}`,
  ];
  const tokenShaped = /bat_[a-z2-7]{52}/i;
  const invisible = /[\u200b-\u200f\u2060\ufeff]/g;

  it("leave no token-shaped text in the plain text, the rendered text or the blocks", () => {
    const shown = inputs
      .map((input, index) => {
        const body = bodyOf(9100 + index);
        // Inline, and at the end of the text.
        return [`see ${input(body)} now`, `see ${input(body)}`].some((text) =>
          [redactText(text), markdownText(text), JSON.stringify(parseMarkdown(text))].some((output) => tokenShaped.test(output.replace(invisible, ""))),
        )
          ? index
          : -1;
      })
      .filter((index) => index >= 0);
    // Indexes only: an output can hold a body.
    expect(shown).toEqual([]);
  });

  it("keeps a letter or a digit right before bat_ as written (the web's left edge; the daemon refuses new writes)", () => {
    // What the web shows today, so that a later change is visible.
    const kept = ["com", "3"].map((before, index) => {
      const body = bodyOf(9200 + index);
      const text = `see ${before}bat_${body} now`;
      return [redactText(text) === text, markdownText(text).includes(`bat_${body}`), JSON.stringify(parseMarkdown(text)).includes(`bat_${body}`)];
    });
    expect(kept).toEqual([
      [true, true, true],
      [true, true, true],
    ]);
  });
});

describe("the named references load on demand, fail-closed", () => {
  // A fresh module, so the table has not loaded: the file's own copy loads
  // it in the top-level `beforeAll`.
  const TAIL = "q7".repeat(26);
  const [A, B] = [TAIL.slice(0, 26), TAIL.slice(26)];
  const shows = (text: string): boolean => text.includes(A) || text.includes(B);
  const source = `see bat&lowbar;${TAIL} now`;
  afterEach(() => {
    vi.doUnmock("./tokenEntities");
    vi.resetModules();
  });

  it("hides what a pending reference could join, starts no load without one, and redacts only the token after the load", async () => {
    vi.resetModules();
    const fresh = await import("./safeLinks");
    const { createMemo, createRoot } = await import("solid-js");
    // No `&` and a letter (or only `&amp;`): no load.
    for (const text of ["a & b", "&#97;bc", "Tom &amp; Jerry", "&amp no semicolon", "50% & 7", "&1x;", `bat_${TAIL}`]) fresh.redactText(text);
    expect(fresh.tokenTableState()).toBe("idle");
    // A reactive view of a token behind a named reference, before the table.
    const view = createRoot((dispose) => ({ text: createMemo(() => fresh.redactText(source)), dispose }));
    expect(fresh.tokenTableState()).toBe("loading");
    expect(shows(view.text()), "hidden before the load").toBe(false);
    // Short text with a reference stays readable.
    expect(fresh.redactText("Tom &copy; 2026")).toBe("Tom &copy; 2026");
    await fresh.loadTokenTable();
    expect(fresh.tokenTableState()).toBe("loaded");
    // The view redacted again, and only the token's 52 characters go.
    expect(view.text()).toBe("see bat&lowbar;… now");
    expect(fresh.redactText("Tom &copy; 2026")).toBe("Tom &copy; 2026");
    view.dispose();
  });

  // A pending reference can be any value, also one that a later pass
  // joins with what follows it (an escape, a numeric reference, a name's `;`).
  const joined = (): Array<[string, string]> => [
    ["a pending percent sign", `see bat_${TAIL.slice(0, 20)}&percnt;71${TAIL.slice(21)} now`],
    ["a pending number sign", `see bat_${TAIL.slice(0, 20)}&&num;113;${TAIL.slice(21)} now`],
    ["a pending semicolon", `see bat&lowbar&semi;${TAIL} now`],
  ];

  it("hides the whole run that a pending reference can join, while the table loads and after it", async () => {
    vi.resetModules();
    const fresh = await import("./safeLinks");
    for (const [label, text] of joined()) expect(fresh.redactText(text), `${label}: pending`).toBe("see … now");
    await fresh.loadTokenTable();
    for (const [label, text] of joined()) expect(shows(fresh.redactText(text)), `${label}: loaded`).toBe(false);
  });

  // A pending reference with what follows it can be a line break, so
  // blanks next to it can be held or continuation syntax, not a stop.
  const broken = (): Array<[string, string]> => [
    ["a pending line break, spaces", `see bat_${TAIL.slice(0, 26)}&percnt;0A   ${TAIL.slice(26)} now`],
    ["a pending line break, a tab and a no-break space", `see bat_${TAIL.slice(0, 26)}\t&percnt;0A\u00a0${TAIL.slice(26)} now`],
    ["a pending line break, a quote marker", `see bat_${TAIL.slice(0, 26)}&percnt;0A> ${TAIL.slice(26)} now`],
  ];

  it("hides the whole run across blanks next to a pending line break", async () => {
    vi.resetModules();
    const fresh = await import("./safeLinks");
    for (const [label, text] of broken()) expect.soft(fresh.redactText(text), `${label}: pending`).toBe("see … now");
    await fresh.loadTokenTable();
    for (const [label, text] of broken()) expect.soft(shows(fresh.redactText(text)), `${label}: loaded`).toBe(false);
    vi.resetModules();
    vi.doMock("./tokenEntities", () => {
      throw new Error("offline");
    });
    const failing = await import("./safeLinks");
    await failing.loadTokenTable().catch(() => undefined);
    for (const [label, text] of broken()) expect.soft(failing.redactText(text), `${label}: failed load`).toBe("see … now");
  });

  it("hides the whole run that a pending reference can join after a failed load", async () => {
    vi.resetModules();
    vi.doMock("./tokenEntities", () => {
      throw new Error("offline");
    });
    const failing = await import("./safeLinks");
    await failing.loadTokenTable().catch(() => undefined);
    expect(failing.tokenTableState()).toBe("failed");
    for (const [label, text] of joined()) expect(failing.redactText(text), `${label}: failed load`).toBe("see … now");
  });

  it("keeps the text hidden when the table fails to load", async () => {
    vi.resetModules();
    vi.doMock("./tokenEntities", () => {
      throw new Error("offline");
    });
    const failing = await import("./safeLinks");
    const before = failing.redactText(source);
    expect(shows(before)).toBe(false);
    await failing.loadTokenTable().catch(() => undefined);
    expect(failing.tokenTableState()).toBe("failed");
    expect(failing.redactText(source)).toBe(before);
  });
});

// The token gate (G2 to G7). Each input is built at run
// time by `testForms.ts` from neutral steps; names and messages carry ids only.
describe("the token gate", () => {
  const BODY = seededBody(0x113);
  /** Whether any 20 consecutive characters of the body show in `text`, with invisible characters left out. */
  const leaks = (text: string): boolean => {
    const seen = text.replace(/[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu, "");
    for (let k = 0; k + 20 <= BODY.length; k += 1) if (seen.includes(BODY.slice(k, k + 20))) return true;
    return false;
  };

  it("G2: a title's text and a mention label never join into a token", () => {
    const handle = "helper";
    const { title, displayName } = gateTitle(BODY, handle);
    const at = title.indexOf("@");
    const start = new TextEncoder().encode(title.slice(0, at)).length;
    const spans = mentionSpans(title, [{ start, len: handle.length + 1, agent: { id: "agt_helper1", name: handle } }]);
    expect(spans.length, "G2 setup").toBe(1);
    const shown = titleParts(title, spans, () => displayName)
      .map((part) => (typeof part === "string" ? part : redactText(part.label)))
      .join("");
    expect(leaks(shown), "G2").toBe(false);
  });

  it("G3: a route's slug and search carry no token", () => {
    const form = encodeURIComponent(gateForm("G3", BODY));
    expect.soft(leaks(parseRoute(`#/b/${form}`)?.slug ?? ""), "G3 slug").toBe(false);
    expect.soft(leaks(parseUnifiedRoute(`#/unified/b/${form}/i/1`)?.item?.slug ?? ""), "G3 unified slug").toBe(false);
    expect.soft(leaks(hashQuery(`#/b/web?q=${form}`)), "G3 query").toBe(false);
    // A real slug and search are unchanged.
    expect([parseRoute("#/b/web-app")?.slug, hashQuery("#/b/web?q=login")], "G3 plain").toEqual(["web-app", "login"]);
  });

  it("G5: a capped preview never shows part of a token that the read cuts", () => {
    const bytes = new TextEncoder().encode(gatePreview(BODY, TEXT_PREVIEW_MAX));
    const read = new TextDecoder().decode(bytes.slice(0, TEXT_PREVIEW_MAX + PREVIEW_OVERREAD));
    // The text before the encoded run holds no `%`: past the prefix's four escapes, one more means part of the payload shows.
    expect(withheldTail(read, "text").split("%").length - 1 <= 4, "G5 preview").toBe(true);
  });

  it("G7: maps offsets through many edits in linear work (a forward pointer)", () => {
    const steps = (count: number): number => {
      let text = "";
      for (let k = 0; k < count; k += 1) text += `x ${gateForm("G3", seededBody(k))} `;
      const tracked = redactTracked(text);
      const offsets = Array.from({ length: Math.floor(text.length / 4) }, (_, k) => k * 4);
      return countWork(() => {
        for (const offset of offsets) tracked.at(offset);
      });
    };
    const small = steps(16);
    const large = steps(64);
    expect(small > 0 && large <= 5 * small, `G7 offsets: steps ${small} -> ${large}`).toBe(true);
  });

  it("G7: merges the edits in linear work (no sort)", () => {
    const steps = (count: number): number => {
      let text = "";
      for (let k = 0; k < count; k += 1) text += `see http://127.0.0.1:4567/#token=v${k} and ${gateForm("G3", seededBody(k))} `;
      return countWork(() => redactEdits(text));
    };
    const small = steps(64);
    const large = steps(256);
    expect(small > 0 && large <= 5 * small, `G7 edits: steps ${small} -> ${large}`).toBe(true);
  });
});

// The exact reading's spec: each finding of review run 3
// and the gate's G1, against the spec. A form inside the spec is hidden on
// every surface; a named limit is not hidden. Inputs are built at run time
// from neutral steps; names and messages carry ids only.
describe("the exact reading's spec", () => {
  const BODY = seededBody(0x313);
  const IGNORED = /[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu;
  /** Whether any 20 consecutive characters of the body show in `text`, invisible characters left out. */
  const leaks = (text: string): boolean => {
    const seen = text.replace(IGNORED, "");
    for (let k = 0; k + 20 <= BODY.length; k += 1) if (seen.includes(BODY.slice(k, k + 20))) return true;
    return false;
  };
  const surfaces = (source: string): boolean[] => {
    const { nodes, attributes } = render(source);
    const text = markdownText(source);
    return [leaks(textOf(nodes)), attributes.some(([, , v]) => leaks(v)), leaks(text), leaks(redactText(text))];
  };
  const STEM = PREFIX.slice(0, 3);
  const UNDER = PREFIX.slice(3);

  it("hides a token split by marks, an invisible character and a piece edge", () => {
    expect.soft(surfaces(`[${STEM}](https://example.com)${GAP}*${UNDER}${BODY}`), "marks and an invisible character at a piece edge").toEqual([false, false, false, false]);
    expect.soft(surfaces(`${STEM}*${UNDER}\\\n${BODY}`), "an underscore before a hard break").toEqual([false, false, false, false]);
  });

  it("hides a token that a code span shows as written inside a reference-made escape", () => {
    // A reference gives the escape's `%`; the code span starts inside the escape, so the page shows its last byte as written.
    const source = `x&percnt;D6%\`${"BA"}${PREFIX.slice(2)}${BODY}\``;
    expect(surfaces(source), "a code span inside a reference-made escape").toEqual([false, false, false, false]);
    // With no piece edge, the prefix as written and the body decoded are two
    // readings: no one reading holds a token, so it is a named limit.
    const limit = `x&percnt;D6%BA${PREFIX.slice(2)}${BODY.slice(0, 20)}%${(BODY.charCodeAt(20)).toString(16)}${BODY.slice(21)}`;
    expect(redactText(limit) === limit, "two readings, a named limit").toBe(true);
  });

  // A known limit, not the wanted result: a plain-text surface
  // reads its text as plain text, so a body that an inline mark splits is a
  // token there only in the Markdown reading, which it does not apply. PR
  // #173's write-time guard refuses such text in a new write; text stored
  // before it waits for a one-time stored-text pass (a follow-up).
  it("known limit: a plain-text surface shows a body that an inline mark splits, which a Markdown field hides", () => {
    const source = `${PREFIX}${BODY.slice(0, 26)}*${BODY.slice(26)}*`;
    expect([leaks(projectTokens(source, true).text), leaks(projectTokens(source).text)], "Markdown field hidden; plain text a known limit").toEqual([false, true]);
  });

  it("keeps ordinary text whole when a reference expands next to a near-token", () => {
    const text = `${PREFIX}${BODY.slice(0, 51)}&fjlig; done`;
    expect([redactText(text) === text, markdownText(text).includes("…")], "a reference that expands next to a near-token").toEqual([true, false]);
  });

  it("reads mixed encodings in the spec's order: one revealed reference is hidden, other orders are named limits (G1)", () => {
    const { attributes } = render(gateForm("G1-href", BODY));
    expect.soft(surfaces(gateForm("G1b", BODY)), "G1b").toEqual([false, false, false, false]);
    expect.soft(attributes.some(([, name, v]) => name === "href" && leaks(v)), "G1-href").toBe(false);
    for (const id of ["G1a", "G1c"] as const) {
      const form = gateForm(id, BODY);
      expect.soft([redactText(form) === form, markdownText(form).includes("…")], `${id} is a named limit`).toEqual([true, false]);
    }
  });

  it("writes no token into the address or the history (the spec's hash and history surfaces)", () => {
    vi.stubGlobal("location", { origin: "http://127.0.0.1:4567", pathname: "/" });
    try {
      const token = encodeURIComponent(`${PREFIX}${BODY}`);
      expect([leaks(decodeURIComponent(here(`?q=${token}#/b/web`))), leaks(here(`#/b/web?q=${token}`))], "address").toEqual([false, false]);
      expect(here("#/b/web-app/i/3"), "a plain address").toBe("http://127.0.0.1:4567/#/b/web-app/i/3");
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("hides a run through an inline mark next to a pending reference (the fail-closed state)", async () => {
    // The reference that an escape reveals is pending; the Markdown reading can leave the mark after it out.
    const pieces = [STEM, "%26lowbar;", "*", BODY.slice(0, 15), "%E2%80%8B", BODY.slice(15, 22), "%E2%80%8B", BODY.slice(22, 39), "%E2%80%8B", BODY.slice(39)];
    const text = pieces.join("");
    vi.resetModules();
    const pending = await import("./safeLinks");
    const edits = pending.redactEdits(text, new Set([3, 11, 44]), true);
    const body = text.length - BODY.length - 3 * 9;
    const bare: number[] = [];
    for (let k = body; k < text.length; k += 1) if (!edits.some((e) => k >= e.start && k < e.start + e.removed)) bare.push(k);
    expect(bare.length, "pending mark").toBe(0);
    vi.resetModules();
  });

  it("counts a table load as failed after its timeout, and keeps the text hidden", async () => {
    const form = `see ${PREFIX.slice(0, 3)}&lowbar;${BODY} now`;
    vi.useFakeTimers();
    try {
      vi.resetModules();
      // A chunk that never arrives.
      vi.doMock("./tokenEntities", () => new Promise(() => undefined));
      const fresh = await import("./safeLinks");
      const load = fresh.loadTokenTable().catch(() => "failed");
      expect([fresh.tokenTableState(), leaks(fresh.redactText(form))], "loading").toEqual(["loading", false]);
      await vi.advanceTimersByTimeAsync(fresh.TABLE_LOAD_TIMEOUT_MS);
      expect([await load, fresh.tokenTableState(), leaks(fresh.redactText(form))], "timed out").toEqual(["failed", "failed", false]);
    } finally {
      vi.doUnmock("./tokenEntities");
      vi.resetModules();
      vi.useRealTimers();
    }
  });

  it("reads in linear work: long references, many constructs, many piece edges", () => {
    const shapes: Array<[string, (n: number) => { text: string; edges: Set<number> }]> = [
      [
        "one revealed reference of long references, with a piece edge before each",
        (n) => {
          let text = "x&#";
          const edges = new Set<number>();
          for (let k = 0; k < n; k += 1) {
            edges.add(text.length);
            text += `&#${"0".repeat(60)}48;`;
          }
          return { text: `${text}98;at_q7`, edges };
        },
      ],
      ["many constructs", (n) => ({ text: "ba%74&#95;&lowbar;%E2%80%8B&#x62;q7 ".repeat(n), edges: new Set<number>() })],
      [
        "many piece edges inside escapes",
        (n) => {
          let text = "";
          const edges = new Set<number>();
          for (let k = 0; k < n; k += 1) {
            text += "x%6";
            edges.add(text.length);
            text += "bat_q7q7 ";
          }
          return { text, edges };
        },
      ],
    ];
    for (const [label, make] of shapes) {
      const steps = (n: number): number => {
        const { text, edges } = make(n);
        return countWork(() => void redactEdits(text, edges, true));
      };
      const small = steps(200);
      const large = steps(800);
      expect.soft(small > 0 && large <= 5 * small, `linear work, ${label}: steps ${small} -> ${large}`).toBe(true);
    }
  }, LINEAR_TIMEOUT_MS);
});

// The token gate's second round (G2-1 to G2-8). Inputs come
// from `testForms.ts` at run time; names and messages carry ids only.
describe("the token gate, second round", () => {
  const escapeOf = (c: string): string => `%${(c.codePointAt(0) as number).toString(16).toUpperCase().padStart(2, "0")}`;
  /** Whether any 20 consecutive characters of `body` show in `text`, invisible characters left out. */
  const leaksOf = (body: string, text: string): boolean => {
    const seen = text.replace(/[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu, "");
    for (let k = 0; k + 20 <= body.length; k += 1) if (seen.includes(body.slice(k, k + 20))) return true;
    return false;
  };

  it("G2-2: a mark run reaches a link's piece edge past collapsed invisible characters", () => {
    const body = seededBody(0x222);
    const source = gate2Form("G2-2", body);
    expect([leaksOf(body, textOf(render(source).nodes)), leaksOf(body, markdownText(source))], "G2-2: rendered, markdownText").toEqual([false, false]);
  });

  it("G2-4: a capped preview cut inside a reference never shows part of the payload", () => {
    const body = seededBody(0x244);
    const bytes = new TextEncoder().encode(gate2Preview(body, TEXT_PREVIEW_MAX));
    const read = new TextDecoder().decode(bytes.slice(0, TEXT_PREVIEW_MAX + PREVIEW_OVERREAD));
    expect(withheldTail(read, "text").includes(body.slice(0, 20)), "G2-4").toBe(false);
  });

  it("G2-6: tries at piece edges inside a long revealed reference cost linear work", () => {
    // An escaped `&#x`, then long references that each read as `b`, with a piece edge before each.
    const shape = (n: number): { text: string; edges: Set<number> } => {
      let text = `${escapeOf("&")}${escapeOf("#")}x`;
      const edges = new Set<number>();
      for (let k = 0; k < n; k += 1) {
        edges.add(text.length);
        text += `&#${"0".repeat(70)}${PREFIX.charCodeAt(0)};`;
      }
      return { text: `${text};${PREFIX.slice(1)}q7`, edges };
    };
    const steps = (n: number): number => {
      const { text, edges } = shape(n);
      return countWork(() => void redactEdits(text, edges, true));
    };
    const small = steps(200);
    const large = steps(800);
    expect(small > 0 && large <= 5 * small, `G2-6: steps ${small} -> ${large}`).toBe(true);
  }, LINEAR_TIMEOUT_MS);

  it("G2-1: while the table is pending or failed, a construct next to a pending reference never ends the hidden run", async () => {
    const body = seededBody(0x211);
    const form = gate2Form("G2-1", body);
    const tail = body.slice(25, 50);
    expect(redactText(form).includes(tail), "G2-1 loaded").toBe(false);
    try {
      vi.resetModules();
      const pending = await import("./safeLinks");
      expect(pending.redactText(form).includes(tail), "G2-1 pending").toBe(false);
      vi.resetModules();
      vi.doMock("./tokenEntities", () => {
        throw new Error("offline");
      });
      const failed = await import("./safeLinks");
      await failed.loadTokenTable().catch(() => undefined);
      expect(failed.redactText(form).includes(tail), "G2-1 failed").toBe(false);
    } finally {
      vi.doUnmock("./tokenEntities");
      vi.resetModules();
    }
  });

  it("G2-5: markdownText scans the text it puts together (two blocks join with one line break)", () => {
    const body = seededBody(0x255);
    const source = gate2Form("G2-5", body);
    // The source is a named limit (a blank line); the rendered blocks stay apart.
    expect([redactText(source) === source, leaksOf(body, markdownText(source))], "G2-5: source shown, markdownText hides").toEqual([true, false]);
  });

  it("G2-3: an arrival cleans the address with no token parameter, and the clipboard and hash writes are redacted", async () => {
    const body = seededBody(0x233);
    const path = gate2Form("G2-3", body);
    const written: string[] = [];
    const location = { origin: "http://127.0.0.1:4567", pathname: path, search: "", hash: "#/b/web", href: `http://127.0.0.1:4567${path}#/b/web` };
    vi.stubGlobal("location", location);
    vi.stubGlobal("history", { state: null, replaceState: (_state: unknown, _title: string, url?: string) => void (url !== undefined && written.push(url)), pushState: (_state: unknown, _title: string, url: string) => void written.push(url) });
    vi.stubGlobal("navigator", { clipboard: { writeText: async (text: string) => void written.push(text) } });
    try {
      const { stripToken } = await import("./api/client");
      expect(stripToken(), "G2-3: no sign-in token").toBe(null);
      expect([written.length > 0, written.some((url) => url.includes(body.slice(0, 20)))], "G2-3 address").toEqual([true, false]);
      const egress = await import("./egress");
      await egress.writeClipboard(`see ${path}`);
      egress.setHash(`#/b/${PREFIX}${body}`);
      expect([written.some((text) => text.includes(body.slice(0, 20))), location.hash.includes(body.slice(0, 20))], "G2-3 clipboard, hash").toEqual([false, false]);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("routes every exit through egress.ts: no raw clipboard, history, hash, location or window write in the app source", () => {
    const sources = import.meta.glob<string>("./**/*.{ts,tsx}", { query: "?raw", import: "default", eager: true });
    const RAW: Array<[string, RegExp]> = [
      ["navigator.clipboard", /\bnavigator\.clipboard\b/],
      ["setData", /\.setData\s*\(/],
      ["a history write", /\bhistory\.(?:pushState|replaceState)\s*\(/],
      ["a hash assignment", /\blocation\.hash\s*=(?!=)/],
      ["location.assign or location.replace", /\blocation\.(?:assign|replace)\s*\(/],
      ["window.open", /\bwindow\.open\s*\(/],
    ];
    const found: string[] = [];
    for (const [file, raw] of Object.entries(sources)) {
      if (/\.test\.|\.scratch\.|\/egress\.ts$|\/testForms\.ts$/.test(file)) continue;
      // Code only: block and line comments left out (a `//` after `:` is a URL).
      const code = raw.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:])\/\/.*$/gm, "$1");
      for (const [name, pattern] of RAW) if (pattern.test(code)) found.push(`${file}: ${name}`);
    }
    expect(Object.keys(sources).length, "source files read").toBeGreaterThan(50);
    expect(found, "raw exits outside egress.ts").toEqual([]);
  });

  it("G2-8: a resolved thread's excerpt leaves a named limit visible", () => {
    const line = gate2Form("G2-8", seededBody(0x281, 53));
    expect(resolvedExcerpt(line) === line, "G2-8").toBe(true);
  });
});

describe("the preview cut, the search value and the resolved excerpt", () => {
  const BODY = seededBody(0x404);
  /** Whether any 20 consecutive characters of the body show in `text`, invisible characters left out. */
  const leaks = (text: string): boolean => {
    const seen = text.replace(/[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu, "");
    for (let k = 0; k + 20 <= BODY.length; k += 1) if (seen.includes(BODY.slice(k, k + 20))) return true;
    return false;
  };
  /** The capped read of `text`: the bytes the preview fetches, decoded. */
  const capped = (text: string): string => new TextDecoder().decode(new TextEncoder().encode(text).slice(0, TEXT_PREVIEW_MAX + PREVIEW_OVERREAD));

  it("cuts a capped preview before a token whose read ends in blanks before a line break or after a hard break's backslash", () => {
    const head = `${PREFIX}${BODY.slice(0, 26)}`;
    const rest = `${BODY.slice(26)} done\n${"y".repeat(4000)}`;
    // The read ends inside a long run of blanks that a line break follows.
    const blanks = `${"x".repeat(TEXT_PREVIEW_MAX - 100)} ${head}${" ".repeat(2000)}\n${rest}`;
    // The read ends right after a hard break's backslash, invisible characters before it.
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - (1 + head.length + 3 * 1000 + 1);
    const hard = `${"x".repeat(fill)} ${head}${GAP.repeat(1000)}\\\n${rest}`;
    expect(capped(hard).endsWith("\\"), "the read ends after the backslash").toBe(true);
    for (const [label, text] of [["blanks", blanks], ["hard break", hard]] as const) {
      expect.soft([leaks(redactText(text)), leaks(withheldTail(capped(text), "text")), leaks(withheldTail(capped(text), "markdown"))], `a preview cut, ${label}: whole, text, Markdown`).toEqual([false, false, false]);
    }
  }, LINEAR_TIMEOUT_MS);

  it("redacts the whole search value before it is cut to its length limit", () => {
    const value = `${"x".repeat(240)} ${PREFIX}${BODY}`;
    const hash = `#/b/web?q=${encodeURIComponent(value)}`;
    const query = hashQuery(hash);
    expect([Array.from(query).length <= 256, leaks(query), query.includes(BODY.slice(0, 11))], "search value: capped, no body, no cut part").toEqual([true, false, false]);
  });

  it("shows a short ordinary end of a complete one-line comment in its resolved excerpt", () => {
    const line = `Rotated the key, see ${PREFIX}${seededBody(0x407, 7)}`;
    expect(resolvedExcerpt(line), "a complete one-line comment").toBe(line);
    // A next line can still finish a token: the excerpt is cut before it.
    expect(resolvedExcerpt(`See ${PREFIX}${BODY.slice(0, 30)}\n${BODY.slice(30)}`).includes(BODY.slice(0, 20)), "a next line finishes the token").toBe(false);
  });

  it("cuts a capped preview before a reference that an escape reveals and the read leaves unfinished", () => {
    const head = `${PREFIX}${BODY.slice(0, 26)}${GAP.repeat(1000)}`;
    const code = String(GAP.codePointAt(0));
    const amp = `%${"&".charCodeAt(0).toString(16)}`;
    // The read ends right after the first digit of a reference whose `&` is an escape.
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - new TextEncoder().encode(` ${head}${amp}#${code.charAt(0)}`).length;
    const text = `${"x".repeat(fill)} ${head}${amp}#${code};${BODY.slice(26)} done\n${"y".repeat(4000)}`;
    const read = capped(text);
    expect(read.endsWith(`${amp}#${code.charAt(0)}`), "the read ends inside the reference").toBe(true);
    expect([leaks(redactText(text)), leaks(withheldTail(read, "text")), leaks(withheldTail(read, "markdown"))], "an unfinished revealed reference: whole, text, Markdown").toEqual([false, false, false]);
    expect(withheldTail(read, "text"), "an unfinished revealed reference: the exact safe prefix").toBe(`${"x".repeat(fill)} ${PREFIX}`);
  }, LINEAR_TIMEOUT_MS);

  it("cuts a capped preview before a construct that a later decode step builds on an unfinished one", () => {
    const head = `${PREFIX}${BODY.slice(0, 26)}${GAP.repeat(1000)}`;
    const ref = (c: string): string => `&#${c.charCodeAt(0)};`;
    const bytes = Array.from(new TextEncoder().encode(GAP), (b) => b.toString(16).toUpperCase());
    const forms: Array<[string, string]> = [
      // A multi-byte escape whose later bytes' `%` are references.
      ["an escape byte from a reference", `%${bytes[0]}${ref("%")}${bytes[1]}${ref("%")}${bytes[2]}`],
      // An escaped `&` whose digits are references.
      ["the digits of a revealed reference", `%${"&".charCodeAt(0).toString(16)}#${Array.from(String(GAP.codePointAt(0)), ref).join("")};`],
    ];
    for (const [label, form] of forms) {
      // The read ends inside the form's first reference, after its `&#` and first digit.
      const cut = form.indexOf("&#") + 3;
      const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - new TextEncoder().encode(` ${head}${form.slice(0, cut)}`).length;
      const text = `${"x".repeat(fill)} ${head}${form}${BODY.slice(26)} done\n${"y".repeat(4000)}`;
      const read = capped(text);
      expect.soft(read.endsWith(form.slice(0, cut)), `${label}: the read ends inside it`).toBe(true);
      expect.soft(leaks(redactText(text)), `${label}: whole`).toBe(false);
      expect.soft(withheldTail(read, "text"), `${label}: the exact safe prefix`).toBe(`${"x".repeat(fill)} ${PREFIX}`);
    }
  }, LINEAR_TIMEOUT_MS);

  it("cuts a capped preview before a token whose body a long run of inline marks splits", () => {
    const head = `${PREFIX}${BODY.slice(0, 26)}`;
    // The read ends inside a mark run longer than the probe's reach in the plain reading.
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - (1 + head.length + 5000);
    const text = `${"x".repeat(fill)} ${head}${"*".repeat(6000)}${BODY.slice(26)} done\n${"y".repeat(4000)}`;
    const read = capped(text);
    expect.soft(leaks(redactTracked(text, true).text), "a long mark run: whole").toBe(false);
    expect.soft(withheldTail(read, "text"), "a long mark run: the exact safe prefix").toBe(`${"x".repeat(fill)} ${PREFIX}`);
  });

  it("withholds a capped preview from an unfinished construct and keeps the ordinary text before it", () => {
    const words = "ordinary words before a long reference ";
    const fill = TEXT_PREVIEW_MAX - 2000 - words.length;
    const text = `${"x".repeat(fill)} ${words}&#${"0".repeat(5000)}${GAP.codePointAt(0)};after\n`;
    expect(withheldTail(capped(text), "text"), "an unfinished construct: the exact safe prefix").toBe(`${"x".repeat(fill)} ${words}`);
  });

  it("cuts a capped preview before a token that a blank and an inline mark split from a line break at the read's end", () => {
    const head = `${PREFIX}${BODY.slice(0, 26)}${GAP.repeat(1000)}`;
    // The read ends after a blank and an inline mark; the next line holds the rest of the body.
    const end = " *";
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - new TextEncoder().encode(` ${head}${end}`).length;
    const text = `${"x".repeat(fill)} ${head}${end}\n${BODY.slice(26)} done\n${"y".repeat(4000)}`;
    const read = capped(text);
    expect.soft(read.endsWith(end), "a blank and a mark: the read ends after them").toBe(true);
    expect.soft(leaks(redactTracked(text, true).text), "a blank and a mark: whole").toBe(false);
    expect.soft(withheldTail(read, "text"), "a blank and a mark: the exact safe prefix").toBe(`${"x".repeat(fill)} ${PREFIX}`);
  });

  it("cuts a capped preview before a token that starts inside a complete one, from the read as it is", () => {
    // A complete token whose last body character, after an invisible
    // character, starts a second token that the read cuts.
    const first = seededBody(0x417, 51);
    const second = `${PREFIX.charAt(0)}${GAP}${PREFIX.slice(1)}`;
    const head = `${PREFIX}${first}${GAP}${second}${BODY.slice(0, 30)}${GAP.repeat(1000)}`;
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - new TextEncoder().encode(` ${head}`).length;
    const text = `${"x".repeat(fill)} ${head}${GAP.repeat(500)}${BODY.slice(30)} done\n${"y".repeat(4000)}`;
    const read = capped(text);
    const whole = redactTracked(text, true).text;
    expect.soft([leaks(whole), whole.includes(first.slice(0, 20))], "overlapping tokens: whole").toEqual([false, false]);
    expect.soft(withheldTail(read, "text"), "overlapping tokens: the exact safe prefix").toBe(`${"x".repeat(fill)} ${PREFIX}\u2026${GAP}${PREFIX.slice(1)}`);
  });

  it("cuts a capped preview before a token that stands alone once an earlier token is redacted", () => {
    // A complete token, then a token whose first letter is an escape: the
    // redacted text reads the second one as a token, and the page redacts
    // the cut text again.
    const first = seededBody(0x501, 52);
    const escaped = `%${PREFIX.charCodeAt(0).toString(16)}`;
    const head = `${PREFIX}${first}${escaped}${PREFIX.slice(1)}${BODY.slice(0, 30)}${GAP.repeat(1000)}`;
    const fill = TEXT_PREVIEW_MAX + PREVIEW_OVERREAD - new TextEncoder().encode(` ${head}`).length;
    const text = `${"x".repeat(fill)} ${head}${GAP.repeat(500)}${BODY.slice(30)} done\n${"y".repeat(4000)}`;
    const page = (shown: string): string => redactTracked(shown, true).text;
    expect.soft(leaks(page(page(text))), "a token alone after a redaction: whole").toBe(false);
    // The whole text keeps the same display rule as the cut text.
    expect.soft(leaks(redactShown(text, true)), "the whole text").toBe(false);
    expect.soft(page(withheldTail(capped(text), "text")), "a token alone after a redaction: the exact safe prefix").toBe(`${"x".repeat(fill)} ${PREFIX}\u2026${escaped}${PREFIX.slice(1)}`);
  }, LINEAR_TIMEOUT_MS);

  it("uses the redacted read's bounds for the preview cut", () => {
    const read = capped(`${"x".repeat(TEXT_PREVIEW_MAX - 100)} ${GAP.repeat(150)} ${PREFIX}${BODY} ${"y".repeat(2000)}`);
    const shown = withheldTail(read, "text");
    expect.soft(shown.length).toBeLessThanOrEqual(redactTracked(read, true).text.length - 768);
    expect(leaks(shown)).toBe(false);
  }, LINEAR_TIMEOUT_MS);

  it("cuts the preview at a token boundary", () => {
    const before = `${"x".repeat(TEXT_PREVIEW_MAX - 40)}\n\n${PREFIX}`;
    const escaped = `%${PREFIX.charCodeAt(0).toString(16)}${PREFIX.slice(1)}`;
    const read = capped(`${before}${seededBody(0x501)}${escaped}${BODY.slice(0, 30)}${GAP.repeat(20)}${BODY.slice(30)} ${"y".repeat(2000)}`);
    const bodyStart = before.length + 1 + escaped.length;
    for (const kind of ["text", "markdown"] as const) {
      const shown = withheldTail(read, kind);
      expect.soft(leaks(shown), kind).toBe(false);
      expect.soft(shown.length, kind).toBeLessThanOrEqual(bodyStart);
    }
    // The cut at the cap stays at a span boundary.
    const body = seededBody(0x418, 44);
    const outer = `${escaped}${body}${PREFIX.slice(0, 3)}_${seededBody(0x419, 5)}`;
    const fill = TEXT_PREVIEW_MAX - (1 + PREFIX.length + 1 + outer.length);
    const text = `${"x".repeat(fill)} ${PREFIX}${seededBody(0x501)}${outer} done\n${"y".repeat(4000)}`;
    const page = (value: string): string => redactTracked(value, true).text;
    const whole = page(page(text));
    for (const kind of ["text", "markdown"] as const) {
      const visible = page(withheldTail(capped(text), kind));
      expect.soft(visible.includes(body.slice(0, 20)), `${kind}: at the cap`).toBe(false);
      expect.soft(whole.startsWith(visible), `${kind}: at the cap`).toBe(true);
    }
  }, LINEAR_TIMEOUT_MS);

  it("caps the preview and reads an unchanged full read once", () => {
    const read = capped("x".repeat(TEXT_PREVIEW_MAX + 2 * PREVIEW_OVERREAD));
    const decoder = vi.spyOn(safeLinks, "decodedView");
    const redactor = vi.spyOn(safeLinks, "redactEdits");
    try {
      expect.soft(withheldTail(read, "text").length).toBe(TEXT_PREVIEW_MAX);
      expect(decoder.mock.calls.filter(([source]) => source === read).length).toBe(3);
      expect(redactor).toHaveBeenCalledTimes(2 * 52);
    } finally {
      redactor.mockRestore();
      decoder.mockRestore();
    }
  }, LINEAR_TIMEOUT_MS);

  it("redacts a capped Markdown preview in the shared reading of a literal CR and an escaped LF", () => {
    // A literal CR and an escaped LF read as one line break, so the token is whole.
    const line = `see ${PREFIX}${BODY.slice(0, 26)}\r%0A${BODY.slice(26)} done`;
    const text = `intro\n\n${line}\n\n${"plain line\n\n".repeat(25000)}`;
    const shown = withheldTail(capped(text), "markdown");
    expect.soft(leaks(redactTracked(text, true).text), "a CR and an escaped LF: whole").toBe(false);
    expect.soft([leaks(shown), shown.includes(`see ${PREFIX}`)], "a CR and an escaped LF: capped Markdown, ordinary text kept").toEqual([false, true]);
  });

  it("reads a decoded marker value as text, never as a pending reference", () => {
    for (const form of ["numeric", "percent"] as const) {
      const text = buildVector([["text", "see "], ["body", 60, 5], ["text", String.fromCodePoint(0xfdd1)], ["encode", form], ["text", " done"]], `a decoded marker, ${form}`);
      expect.soft(redactText(text), `a decoded marker, ${form}`).toBe(text);
    }
  });

  it("hides a body that inline marks split in a capped plain-text preview", () => {
    const text = `${"x".repeat(100)} ${PREFIX}${BODY.slice(0, 26)}*${BODY.slice(26)}* done\n${"y".repeat(TEXT_PREVIEW_MAX + 2 * PREVIEW_OVERREAD)}`;
    expect(leaks(withheldTail(capped(text), "text")), "a mark-split body in a capped plain-text read").toBe(false);
  });

  it("shows the short ordinary end of a complete one-line heading or code block in its resolved excerpt", () => {
    const end = `${PREFIX}${seededBody(0x407, 7)}`;
    expect(resolvedExcerpt(`## Rotated, see ${end}`), "a complete one-line heading").toBe(`Rotated, see ${end}`);
    expect(resolvedExcerpt(["```", `see ${end}`, "```"].join("\n")), "a complete one-line code block").toBe(`see ${end}`);
  });
});
