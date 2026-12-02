// Committed by request (the brief asked for web unit cases for
// serialization, paste, Backspace on a chip and mixed text): this model
// decides which text is stored as a real mention, the notification
// contract, and mirrors the daemon's mention parser for untrusted text.
import { describe, expect, it } from "vitest";
import { chipStatus, codeRanges, deleteBackward, deleteForward, demoteChips, linkRanges, MAX_DISTINCT_MENTIONS, MAX_MENTION_OCCURRENCES, recognizedMentions, modelLength, parseText, pick, queryAt, replaceRange, serialize, sliceSegments, type ChipAgent, type Segment } from "./richText";

const alice: ChipAgent = { id: "agt_alice", name: "alice" };
const bob: ChipAgent = { id: "agt_bob", name: "bob.dev" };
const known = new Map([alice, bob].map((a) => [a.name, a]));
const resolve = (name: string): ChipAgent | undefined => known.get(name);
const chip = (agent: ChipAgent): Segment => ({ t: "chip", agent });
const t = (text: string): Segment => ({ t: "text", text });

describe("rich comment text: serialization", () => {
  it("stores a chip as @handle and reads it back as the same chip (chip → @handle → chip)", () => {
    const segments = [t("Ping "), chip(alice), t(" and "), chip(bob), t(", thanks.")];
    const stored = serialize(segments);
    expect(stored).toBe("Ping @alice and @bob.dev, thanks.");
    expect(parseText(stored, resolve)).toEqual(segments);
  });

  it("keeps every chip a real mention: spaces where neighbours would extend or hide it", () => {
    // Text glued after a chip would extend the name; a letter before would hide the `@`.
    expect(serialize([t("x"), chip(alice), t("s")])).toBe("x @alice s");
    expect(serialize([chip(alice), t(".bob")])).toBe("@alice .bob");
    expect(serialize([chip(alice), t("/x")])).toBe("@alice /x");
    expect(serialize([chip(alice), chip(bob)])).toBe("@alice @bob.dev");
    // Punctuation the daemon trims stays as typed.
    expect(serialize([chip(alice), t(". Done")])).toBe("@alice. Done");
    expect(serialize([t("("), chip(alice), t(")")])).toBe("(@alice)");
  });

  it("parses mixed text: known names become chips, unknown names and non-mentions stay text", () => {
    const stored = "Hi @alice, @nobody here; mail a@alice.dev, see https://x.dev/@alice, @alice/x and @alice@host.";
    expect(parseText(stored, resolve)).toEqual([t("Hi "), chip(alice), t(", @nobody here; mail a@alice.dev, see https://x.dev/@alice, @alice/x and @alice@host.")]);
    // Case-insensitive like the daemon; the chip keeps the handle.
    expect(parseText("@ALICE", resolve)).toEqual([chip(alice)]);
  });

  it("never makes a chip of an escaped or code @name", () => {
    expect(parseText("\\@alice", resolve)).toEqual([t("\\@alice")]);
    expect(parseText("say `@alice` or ``a `@alice` b``", resolve)).toEqual([t("say `@alice` or ``a `@alice` b``")]);
    expect(parseText("```\n@alice\n```\nthen @alice", resolve)).toEqual([t("```\n@alice\n```\nthen "), chip(alice)]);
    // An unclosed fence runs to the end; fences in quotes and list items count.
    expect(parseText("```\n@alice", resolve)).toEqual([t("```\n@alice")]);
    expect(parseText("> ```\n> @alice\n> ```", resolve)).toEqual([t("> ```\n> @alice\n> ```")]);
    // An escaped backslash does not escape the `@`.
    expect(parseText("\\\\@alice", resolve)).toEqual([t("\\\\"), chip(alice)]);
  });

  it("finds fenced and inline code ranges", () => {
    expect(codeRanges("a `b` c")).toEqual([[2, 5]]);
    expect(codeRanges("a \\`b` c")).toEqual([]);
    expect(codeRanges("x\n```\ny\n```\nz")).toEqual([[2, 11]]);
  });
});

describe("rich comment text: URLs as the daemon finds them", () => {
  it("never makes a chip or opens the list in a bare URL (no scheme), as the daemon skips it", () => {
    for (const url of ["example.com/@alice", "docs.example.dev/u/@alice", "10.0.0.1/@alice", "localhost/@alice", "www.x/@alice"]) {
      expect(parseText(`see ${url} now`, resolve)).toEqual([t(`see ${url} now`)]);
      expect(queryAt([t(`see ${url.slice(0, -3)}`)], 4 + url.length - 3)).toBeNull();
    }
    // Not a URL host: still a mention.
    expect(parseText("foo/@alice", resolve)).toEqual([t("foo/"), chip(alice)]);
    expect(parseText("(@alice)", resolve)).toEqual([t("("), chip(alice), t(")")]);
  });
});

describe("rich comment text: links as the daemon skips them", () => {
  it("never makes a chip in a link destination, a quoted title with spaces included, or an autolink", () => {
    const link = '[docs](https://x.dev/a "ask @alice first") then @alice';
    expect(parseText(link, resolve)).toEqual([t('[docs](https://x.dev/a "ask @alice first") then '), chip(alice)]);
    expect(linkRanges(link)).toEqual([[6, 42]]);
    expect(parseText("<https://x.dev/@alice> @alice", resolve)).toEqual([t("<https://x.dev/@alice> "), chip(alice)]);
    // A chip moved into a link title is demoted.
    const inTitle = [t('[d](u "ask '), chip(alice), t('")')];
    expect(demoteChips(inTitle).segments).toEqual([t('[d](u "ask @alice")')]);
    // No typeahead in a closed link's title either.
    expect(queryAt([t('[d](u "ask @al")')], 14)).toBeNull();
  });
});

describe("rich comment text: emails as the daemon reads them", () => {
  it("never makes a chip of an email address, its local part punctuation included", () => {
    expect(parseText("**@bob.dev** and '@bob.dev' and x+@bob.dev", resolve)).toEqual([t("**@bob.dev** and '@bob.dev' and x+@bob.dev")]);
    // An undotted handle after the same punctuation is a mention: no email domain.
    expect(parseText("**@alice**", resolve)).toEqual([t("**"), chip(alice), t("**")]);
    expect(queryAt([t("**@bob.d")], 8)).toBeNull();
    expect(queryAt([t("**@al")], 5)).toEqual({ start: 2, end: 5, prefix: "al" });
  });

  it("keeps a picked dotted handle a mention: a space where the text before would make it an email", () => {
    expect(serialize([t("**"), chip(bob), t("**")])).toBe("** @bob.dev**");
    expect(serialize([t("**"), chip(alice), t("**")])).toBe("**@alice**");
    expect(parseText(serialize([t("**"), chip(bob), t("**")]), resolve)).toEqual([t("** "), chip(bob), t("**")]);
  });

  it("reads a link title's parentheses as text", () => {
    const link = '[d](https://x "a (b) @alice c") @alice';
    expect(parseText(link, resolve)).toEqual([t('[d](https://x "a (b) @alice c") '), chip(alice)]);
  });
});

describe("rich comment text: the daemon's per-text limits", () => {
  const agent = (n: number): ChipAgent => ({ id: `agt_${n}`, name: `a${n}` });
  it("a chip past 20 distinct names or 64 occurrences is text: the daemon would not notify it", () => {
    const distinct = Array.from({ length: MAX_DISTINCT_MENTIONS + 1 }, (_, n) => [chip(agent(n)), t(" ")]).flat();
    const demoted = demoteChips(distinct).segments;
    expect(demoted.filter((s) => s.t === "chip")).toHaveLength(MAX_DISTINCT_MENTIONS);
    expect(serialize(demoted)).toBe(serialize(distinct));
    // Unknown names count too, as the daemon counts every name it reads.
    const typed = Array.from({ length: MAX_DISTINCT_MENTIONS }, (_, n) => `@x${n}`).join(" ");
    expect(demoteChips([t(`${typed} `), chip(alice)]).segments).toEqual([t(`${typed} @alice`)]);
    // Repeats of an allowed name count up to 64 occurrences.
    const repeats = Array.from({ length: MAX_MENTION_OCCURRENCES + 1 }, () => [chip(alice), t(" ")]).flat();
    expect(demoteChips(repeats).segments.filter((s) => s.t === "chip")).toHaveLength(MAX_MENTION_OCCURRENCES);
    expect(recognizedMentions("@a @b @a").size).toBe(3);
  });

  it("a quoted closing fence does not close an unquoted fence", () => {
    expect(codeRanges("```\n> ```\n@alice")).toEqual([[0, 16]]);
    expect(parseText("```\n> ```\n@alice", resolve)).toEqual([t("```\n> ```\n@alice")]);
    expect(parseText("> ```\n> x\n> ```\n@alice", resolve)).toEqual([t("> ```\n> x\n> ```\n"), chip(alice)]);
  });
});

describe("rich comment text: copy", () => {
  it("copies the stored text: a chip as @handle, never its rendering", () => {
    const segments = [t("Hi "), chip(alice), t(" and "), chip(bob), t("!")];
    expect(serialize(sliceSegments(segments, 0, modelLength(segments)))).toBe("Hi @alice and @bob.dev!");
    expect(serialize(sliceSegments(segments, 3, 4))).toBe("@alice");
    expect(serialize(sliceSegments(segments, 1, 6))).toBe("i @alice a");
  });
});

describe("rich comment text: paste and delete", () => {
  it("pastes text with @names as chips at the selection", () => {
    const before = [t("Hello world")];
    // Replace "world" (6..11) with the pasted text.
    const pasted = parseText("@alice and @bob.dev", resolve);
    const { segments, pos } = replaceRange(before, 6, 11, pasted);
    expect(segments).toEqual([t("Hello "), chip(alice), t(" and "), chip(bob)]);
    expect(pos).toBe(modelLength(segments));
    expect(serialize(segments)).toBe("Hello @alice and @bob.dev");
  });

  it("a pasted name after a backslash or inside code already in the box is no chip (the daemon would not notify)", () => {
    // `\` typed, then `@alice` pasted after it.
    const escapedPaste = replaceRange([t("say \\")], 5, 5, parseText("@alice", resolve));
    expect(escapedPaste.segments).toEqual([t("say \\"), chip(alice)]);
    expect(demoteChips(escapedPaste.segments, escapedPaste.pos)).toEqual({ segments: [t("say \\@alice")], pos: 11, changed: true });
    // Pasted between backticks already typed.
    const inCode = replaceRange([t("a `` b")], 3, 3, parseText("@alice", resolve));
    expect(demoteChips(inCode.segments, inCode.pos)).toEqual({ segments: [t("a `@alice` b")], pos: 9, changed: true });
    // A real mention stays a chip; the caret is unchanged.
    const fine = [t("hi "), chip(alice)];
    expect(demoteChips(fine, 4)).toEqual({ segments: fine, pos: 4, changed: false });
  });

  it("Backspace right after a chip removes it whole; inside text it is left to the browser", () => {
    const segments = [t("Hi "), chip(alice), t(" there")];
    // The chip is unit 3; the caret right after it is 4.
    expect(deleteBackward(segments, 4)).toEqual({ segments: [t("Hi  there")], pos: 3 });
    expect(deleteBackward(segments, 2)).toBeNull();
    expect(deleteBackward(segments, 0)).toBeNull();
    expect(deleteForward(segments, 3)).toEqual({ segments: [t("Hi  there")], pos: 3 });
    expect(deleteForward(segments, 4)).toBeNull();
  });
});

describe("rich comment text: the typeahead query and picking", () => {
  it("opens on @ at a word start and closes after a backslash, in code, in an email or a URL", () => {
    expect(queryAt([t("hi @al")], 6)).toEqual({ start: 3, end: 6, prefix: "al" });
    expect(queryAt([t("@")], 1)).toEqual({ start: 0, end: 1, prefix: "" });
    expect(queryAt([t("hi \\@al")], 7)).toBeNull();
    // A backtick-quoted name, closed or still being typed.
    expect(queryAt([t("hi `@al")], 7)).toBeNull();
    expect(queryAt([t("`x` @al")], 7)).toEqual({ start: 4, end: 7, prefix: "al" });
    expect(queryAt([t("mail a@al")], 9)).toBeNull();
    expect(queryAt([t("https://x.dev/@al")], 17)).toBeNull();
    // Right after a chip the caret is not in a query.
    expect(queryAt([chip(alice)], 1)).toBeNull();
    // A query after a chip and a space.
    expect(queryAt([chip(alice), t(" @b")], 4)).toEqual({ start: 2, end: 4, prefix: "b" });
  });

  it("picks: the query becomes the chip and one space", () => {
    const query = queryAt([t("hi @al")], 6);
    expect(query).not.toBeNull();
    const picked = pick([t("hi @al")], query as NonNullable<typeof query>, alice);
    expect(picked).toEqual({ segments: [t("hi "), chip(alice), t(" ")], pos: 5 });
    // A space already after the query is not doubled.
    const mid = queryAt([t("hi @al there")], 6);
    expect(pick([t("hi @al there")], mid as NonNullable<typeof mid>, alice)).toEqual({ segments: [t("hi "), chip(alice), t(" there")], pos: 5 });
  });
});

describe("rich comment text: a chip's status", () => {
  const now = Date.UTC(2026, 10, 13, 12, 0);
  it("an agent: presence, harness and delegation; a person: presence and role; either: a wait", () => {
    expect(chipStatus({ kind: "agent", harness: "claude", state: "active", parent: { id: "agt_p", name: "lead" } }, { state: "active" }, undefined, false, now)).toEqual({
      dot: "active",
      text: "agent · active · on claude · delegate of @lead",
      waitedOn: false,
    });
    expect(chipStatus({ kind: "human", state: "active" }, { state: "active" }, "admin", true, now)).toEqual({ dot: "active", text: "person · active · admin · this item waits on them", waitedOn: true });
    expect(chipStatus(undefined, undefined, undefined, false, now).text).toBe("unknown agent");
  });
});

// The editor and the daemon must agree on what is a mention, in the safe direction: the editor
// never recognizes (so never keeps as a chip) a mention the daemon drops, or the author sees a
// mention nobody receives. Rows from `board-core/src/mention.rs`'s tests, with the names the
// daemon reads in each, plus the #56 gate's cases (M2).
describe("agreement with the daemon's mention parser", () => {
  const rows: Array<[string, string[]]> = [
    ["@alice x@no a@no ( @bob ),@carol @dave_ @erin. @fay-", ["alice", "bob", "carol", "dave_", "erin", "fay"]],
    ["é@blocked Ω @valid", ["valid"]],
    [
      "email a@b.com and user+tag@host.example; `@inline` ``@double `tick``\n```rust\n@fenced\n```\n~~~\n@tilde\n~~~\n[link](https://host/@destination) https://host/@url www.host/@www bare.example/@bare https://user@host.example/@userinfo \\@escaped and @visible",
      ["visible"],
    ],
    ["```no close\n@one", []],
    ["> ```\n> @quoted\n> ```\n\n@after", ["after"]],
    ["~~~\n```\n@still\n~~~\n@after", ["after"]],
    ["`a\n@inside` @outside", ["outside"]],
    ["# Ping @bob ##", ["bob"]],
    // (a) a fence indented 4 or more spaces is text, so it neither opens nor closes.
    ["    ```\n@indented", ["indented"]],
    ["```\n@x\n    ```\nthanks @bob", []],
    // (b) paragraphs the daemon gives up on: an IDNA host, deep emphasis in link text.
    ["http://xn--/`a @bob `", []],
    ["http://bücher.example/`a @bob `", []],
    ["See https://bücher.example/x @bob", []],
    [`[${"*a* ".repeat(8)}](http://x/) @bob`, []],
    [`[[${"*".repeat(32)}a${"*".repeat(32)}](http://x/)](@bob)`, []],
    // Found by the #23 follow-up's test run: a schemed `xn--` host without a dot, and a list
    // item's fence run inside an open fence (the daemon keeps the fence open).
    ["https://xn--/x @bob", []],
    ["[@bob](https://xn--/x)", []],
    ["@bob\nhttps://xn--/x", []],
    ["- ```\n@bob\n- ```\n@bob", []],
    ["~~~\n@bob\n1. ~~~\n@bob", []],
    // Found by review run 2: a bracket inside link text doesn't restart the depth count.
    [`[${"*".repeat(16)}[x] y](http://x/) @bob`, []],
    // Found by review run 3 (and the fuzzing after it): a fence ends with its list item or quote,
    // a host is percent-decoded and follows the last `@`, an autolink is skipped whole, and a
    // handle running into a bare URL is not a mention.
    ["- item\n    ```\n    @bob\n    ```", []],
    ["- ```\n@a\n```\n@bob", []],
    ["> - ```\n>   @a\n> ```\n@bob", []],
    ["https://b%C3%BCcher.example/ @bob", []],
    ["[x](https://b%C3%BCcher.example/) @bob", []],
    ["https://a@b@xn--c.example/ @bob", []],
    ["https://\\xn--a.com/ @bob", []],
    ["https://__~~~http://ü.de/ @bob", []],
    [`[${"*".repeat(15)}<http://a/]> y](http://x/) @bob`, []],
    ["@bob_http://x/ y", []],
    ["*<```?@al> x", []],
    // Found by review run 4: a destination's host is judged after its escapes are removed, an
    // angle-bracket destination runs to its `>`, and an autolink's body may hold U+00A0.
    ["[x](http://xn\\-\\-a.example/) @bob", []],
    ["[x](http:\\/\\/bücher.example/) @bob", []],
    ["[x](<a)`b>) `@bob` z", []],
    ["<http://a\u00a0`b> `@bob` z", []],
    ["[x](C:\\path) @bob", ["bob"]],
    // Ordinary text the daemon reads as it is: no URL host to judge, so the chips stay.
    ["a naïve résumé.pdf @bob", ["bob"]],
    ["- a\n  ```\n  x\n  ```\n- b @bob", ["bob"]],
    // (c) a Thai vowel sign (U+0E35) is alphanumeric to the daemon: no mention after it.
    ["ดี@bob", []],
    ["\\`@bob`", ["bob"]],
    ["\\\\`@bob`", []],
  ];
  for (const [text, daemon] of rows) {
    it(`never more than the daemon: ${JSON.stringify(text).slice(0, 60)}`, () => {
      const editor = [...recognizedMentions(text).values()].map((name) => name.toLowerCase());
      for (const name of editor) expect(daemon, `the editor keeps @${name} in ${JSON.stringify(text)}`).toContain(name);
    });
  }
});
