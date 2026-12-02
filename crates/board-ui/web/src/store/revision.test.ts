import { describe, expect, it } from "vitest";
import { canPurgeRevisions, readDescriptionRevision } from "./itemController";

describe("readDescriptionRevision", () => {
  it("reads the daemon's flat answer", () => {
    expect(readDescriptionRevision({ item: "tsk_1", revision: 3, text: "new", at: 5, previous_text: "old" })).toEqual({ text: "new", previous: "old" });
    // The first revision has no previous text.
    expect(readDescriptionRevision({ item: "tsk_1", revision: 1, text: "first", at: 5 })).toEqual({ text: "first", previous: "" });
  });

  it("reads a wrapped answer", () => {
    expect(readDescriptionRevision({ revision: { revision: 3, text: "new" }, previous: { text: "old" }, cursor: "dbs_a.1.t" })).toEqual({ text: "new", previous: "old" });
    expect(readDescriptionRevision({ revision: { revision: 3, text: "new" }, previous_text: "older" })).toEqual({ text: "new", previous: "older" });
  });
});

describe("canPurgeRevisions", () => {
  it("offers the purge to the item's owner even after it left the board, and to any member", () => {
    expect(canPurgeRevisions("agt_me", "agt_me", false)).toBe(true);
    expect(canPurgeRevisions("agt_me", "agt_other", true)).toBe(true);
    expect(canPurgeRevisions("agt_me", undefined, true)).toBe(true);
    // Membership unknown: offered, the daemon decides.
    expect(canPurgeRevisions("agt_me", "agt_other", null)).toBe(true);
  });

  it("hides it from a known non-member who does not own the item", () => {
    expect(canPurgeRevisions("agt_me", "agt_other", false)).toBe(false);
    expect(canPurgeRevisions("agt_me", undefined, false)).toBe(false);
    expect(canPurgeRevisions(null, undefined, false)).toBe(false);
  });
});
