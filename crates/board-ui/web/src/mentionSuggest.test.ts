import { describe, expect, it } from "vitest";
import type { Agent } from "./api/types";
import { highlightedIndex, suggestAgents } from "./mentionSuggest";

const agent = (id: string, name: string): Agent => ({ id, name, state: "active", kind: "agent" }) as unknown as Agent;

describe("the mention list: ranking and the highlighted row", () => {
  const old = agent("a1", "mention-a");
  const target = agent("b1", "mention-b");

  it("lists board members first and then by handle; without the member read the list is by handle only", () => {
    expect(suggestAgents([old, target], new Set(["b1"]), "mention-").map((a) => a.id)).toEqual(["b1", "a1"]);
    expect(suggestAgents([old, target], new Set(), "mention-").map((a) => a.id)).toEqual(["a1", "b1"]);
  });

  it("keeps the highlight on the agent the user moved to when the rows are ranked again", () => {
    const before = suggestAgents([old, target], new Set(), "mention-");
    const after = suggestAgents([old, target], new Set(["b1"]), "mention-");
    expect(before[highlightedIndex(before, "b1")]?.id).toBe("b1");
    expect(after[highlightedIndex(after, "b1")]?.id).toBe("b1");
    expect(highlightedIndex(before, "b1")).not.toBe(highlightedIndex(after, "b1"));
  });

  it("highlights the first row when no agent was chosen, or the chosen one is no longer listed", () => {
    const rows = suggestAgents([old, target], new Set(["b1"]), "mention-");
    expect(highlightedIndex(rows, null)).toBe(0);
    expect(highlightedIndex(rows, "gone")).toBe(0);
    expect(highlightedIndex([], "b1")).toBe(0);
  });
});
