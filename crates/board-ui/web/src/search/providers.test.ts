import { expect, it } from "vitest";
import { TITLE_SEARCH_FEATURE, type ItemCard, type MethodName, type Rpc } from "../api/types";
import { titleSearch } from "./providers";

it("shows Duplicate for a search result from a board whose statuses are not loaded", async () => {
  const done: ItemCard = {
    id: "tsk_done",
    board_id: "brd_other",
    kind: "task",
    number: 12,
    title: "Check release notes",
    status_id: "sts_done",
    status_category: "done",
    rank: "a",
    subscriber_count: 0,
    priority: "none",
    version: 1,
    comment_count: 0,
    created_by: { id: "agt_writer", name: "writer" },
    created_at: 1,
    updated_at: 1,
    status_changed_at: 1,
  };
  const duplicate: ItemCard = {
    ...done,
    id: "tsk_duplicate",
    number: 13,
    status_id: "sts_duplicate",
    duplicate_of: { id: done.id, board_id: done.board_id, number: done.number },
  };
  const rpc = (async (method: MethodName) => {
    if (method === "find_items") return { items: [duplicate, done] };
    if (method === "get_board") return { board: { slug: "other" } };
    throw new Error(`Unexpected method: ${method}`);
  }) as Rpc;
  const provider = titleSearch("daemon", {
    manifest: { methods: [], features: [TITLE_SEARCH_FEATURE], events: [] },
    rpc,
  }, {
    kind: "task",
    preferBoard: () => "brd_current",
    slugOf: () => undefined,
    describe: () => ({ fallbackStatus: "Done", open: () => undefined }),
  });

  const results = await provider?.search("release notes");
  expect(results?.map(({ detail }) => detail)).toMatchObject([
    { slug: "other", number: 13, status: "Duplicate", category: "duplicate" },
    { slug: "other", number: 12, status: "Done", category: "done" },
  ]);
});
