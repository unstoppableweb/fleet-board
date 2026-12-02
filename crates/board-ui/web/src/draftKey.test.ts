import { describe, expect, it } from "vitest";
import { DraftKey } from "./draftKey";

describe("DraftKey: one idempotency key per draft", () => {
  const keys = (): DraftKey => {
    let n = 0;
    return new DraftKey(() => `k${(n += 1)}`);
  };

  it("reuses the key for a retry of the same draft and renews it for a changed one", () => {
    const k = keys();
    expect(k.for("wait-1\nYes.")).toBe("k1");
    // A lost answer, retried unchanged: the same key, so the daemon replays it.
    expect(k.for("wait-1\nYes.")).toBe("k1");
    // Edited text: a new request, a new key.
    expect(k.for("wait-1\nYes, queue it.")).toBe("k2");
  });

  it("renews the key when the same text answers another question", () => {
    const k = keys();
    expect(k.for("wait-1\nYes.")).toBe("k1");
    // Re-asked meanwhile: the old key would replay the answer to the old question.
    expect(k.for("wait-2\nYes.")).toBe("k2");
  });

  it("renews the key after a draft was written, even with the same text", () => {
    const k = keys();
    expect(k.for("wait-1\nYes.")).toBe("k1");
    k.settle();
    expect(k.for("wait-1\nYes.")).toBe("k2");
  });

  it("settles only the send it was given: two overlapping sends, and the second's answer is lost", () => {
    const k = keys();
    const first = k.for("Ship it.");
    // A second send starts before the first's answer (another draft, so another key).
    const second = k.for("Ship it today.");
    expect(second).toBe("k2");
    // The first's answer arrives late: it must not clear the second's key.
    k.settle(first);
    // The second's answer is lost: its retry reuses its key, so the daemon replays it instead of writing twice.
    expect(k.for("Ship it today.")).toBe(second);
    // Once the second settles, the same text is a new draft.
    k.settle(second);
    expect(k.for("Ship it today.")).toBe("k3");
  });
});
