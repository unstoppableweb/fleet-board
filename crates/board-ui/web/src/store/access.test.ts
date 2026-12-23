import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiClient } from "../api/client";
import { Access, BoardMap } from "./access";

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("Access", () => {
  it("raises its generation at each end and tells each listener which board ended", () => {
    const access = new Access();
    const heard: (string | undefined)[] = [];
    const off = access.onEnd((board) => heard.push(board));
    access.end("brd_a");
    access.end();
    off();
    access.end("brd_b");
    expect(access.generation).toBe(3);
    expect(heard).toEqual(["brd_a", undefined]);
  });

  it("drops the agent's kept entries of a board on a known loss of that board only", () => {
    const access = new Access(() => "agt_a");
    const dropped: string[] = [];
    const drafts = new BoardMap<string>((draft) => dropped.push(draft));
    for (const [key, board, draft] of [
      ["agt_a\ntsk_1", "brd_a", "dropped"],
      ["agt_a\ntsk_2", "brd_b", "other board"],
      ["agt_b\ntsk_1", "brd_a", "other agent"],
    ] as const) {
      drafts.note(key, board);
      drafts.set(key, draft);
    }
    access.end();
    expect(drafts.size).toBe(3);
    access.end("brd_a");
    expect(dropped).toEqual(["dropped"]);
    expect([...drafts.values()]).toEqual(["other board", "other agent"]);
  });
});

/** A fetch whose requests wait until the test answers them. */
function heldFetch(): ((result: unknown) => void)[] {
  const answers: ((result: unknown) => void)[] = [];
  vi.stubGlobal("fetch", vi.fn(() => new Promise<Response>((resolve) => {
    answers.push((result) => resolve(new Response(JSON.stringify({ ok: true, result }))));
  })));
  return answers;
}

const sent = (answers: unknown[], count: number): Promise<void> => vi.waitFor(() => expect(answers).toHaveLength(count));

describe("an answer that was asked for before access ended", () => {
  it("is not published for a read: the read is sent once more", async () => {
    const answers = heldFetch();
    const client = new ApiClient("bat_secret");
    const read = client.rpc("list_boards", {});
    client.access.end("brd_a");
    answers[0]?.({ items: ["before"] });
    await sent(answers, 2);
    answers[1]?.({ items: ["after"] });
    await expect(read).resolves.toEqual({ items: ["after"] });
  });

  it("is not published for the second send either, and nothing more is sent", async () => {
    const answers = heldFetch();
    const client = new ApiClient("bat_secret");
    const read = client.rpc("list_boards", {});
    const refused = expect(read).rejects.toMatchObject({ code: "unavailable", retryable: true });
    client.access.end();
    answers[0]?.({ items: [] });
    await sent(answers, 2);
    client.access.end();
    answers[1]?.({ items: [] });
    await refused;
    expect(answers).toHaveLength(2);
  });

  it("is returned for a write, which is never sent twice", async () => {
    const answers = heldFetch();
    const client = new ApiClient("bat_secret");
    const write = client.rpc("resolve_thread", { root: "cmt_a" });
    client.access.end("brd_a");
    answers[0]?.({ cursor: "dbs_a.1.x" });
    await expect(write).resolves.toEqual({ cursor: "dbs_a.1.x" });
    expect(answers).toHaveLength(1);
  });
});
