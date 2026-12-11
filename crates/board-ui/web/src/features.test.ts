import { describe, expect, it } from "vitest";
import { ApiError } from "./api/client";
import { allowsBoardSelfJoin, boardMembershipGuidance } from "./features";

describe("board membership guidance", () => {
  const local = "Join this board to move the card.";
  const hosted = "Ask a board administrator for access.";

  it("keeps local guidance with no manifest feature or refusal marker", () => {
    const refusal = new ApiError({ code: "conflict", message: "Not a member", details: { reason: "not_a_member" }, retryable: false }, 409);
    expect(boardMembershipGuidance(local, allowsBoardSelfJoin(), refusal)).toBe(local);
  });

  it("uses grant guidance when the manifest requires a grant, before any write", () => {
    expect(boardMembershipGuidance(local, allowsBoardSelfJoin(["board.join_requires_grant"]))).toBe(hosted);
  });

  it("uses grant guidance when a refusal forbids self-join, even without the manifest feature", () => {
    const refusal = new ApiError({ code: "conflict", message: "Not a member", details: { reason: "not_a_member", self_join_allowed: false }, retryable: false }, 409);
    expect(boardMembershipGuidance(local, true, refusal)).toBe(hosted);
  });
});
