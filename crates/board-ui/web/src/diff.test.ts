import { describe, expect, it } from "vitest";
import { foldDiff, lineDiff, MAX_CELLS } from "./diff";

const render = (before: string, after: string): string[] => lineDiff(before, after).map((l) => `${l.op}${l.text}`);

describe("lineDiff", () => {
  it("marks added, removed and unchanged lines", () => {
    expect(render("a\nb\nc", "a\nB\nc\nd")).toEqual([" a", "-b", "+B", " c", "+d"]);
  });

  it("handles empty sides (a first revision diffs against nothing)", () => {
    expect(render("", "one\ntwo")).toEqual(["+one", "+two"]);
    expect(render("gone", "")).toEqual(["-gone"]);
    expect(render("", "")).toEqual([]);
    expect(render("same", "same")).toEqual([" same"]);
  });

  it("finds the common lines in the middle", () => {
    expect(render("x\n1\n2\n3\ny", "x\n2\n3\n4\ny")).toEqual([" x", "-1", " 2", " 3", "+4", " y"]);
  });

  it("normalizes CRLF", () => {
    expect(render("a\r\nb", "a\nb")).toEqual([" a", " b"]);
  });

  it("falls back to removed-then-added past the table bound", () => {
    const size = Math.ceil(Math.sqrt(MAX_CELLS)) + 2;
    const before = Array.from({ length: size }, (_, i) => `a${i}`).join("\n");
    const after = Array.from({ length: size }, (_, i) => `b${i}`).join("\n");
    const diff = lineDiff(before, after);
    expect(diff).toHaveLength(size * 2);
    expect(diff.slice(0, size).every((l) => l.op === "-")).toBe(true);
    expect(diff.slice(size).every((l) => l.op === "+")).toBe(true);
  });
});

describe("foldDiff", () => {
  it("keeps context around changes and folds long unchanged runs", () => {
    const before = Array.from({ length: 20 }, (_, i) => `l${i}`).join("\n");
    const after = before.replace("l10", "changed");
    const folded = foldDiff(lineDiff(before, after), 2);
    expect(folded.map((l) => (l.op === "skip" ? `…${l.count}` : `${l.op}${l.text}`))).toEqual(["…8", " l8", " l9", "-l10", "+changed", " l11", " l12", "…7"]);
  });

});
