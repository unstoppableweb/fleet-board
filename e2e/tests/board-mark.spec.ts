import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, joinBoard, newAgent, readState, rpc } from "../helpers";

test("All tasks and quick search use the same board appearance", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery", { name: "Delivery" });
  const { item } = await createTask(state, board, "Prepare release", { status: "Queued" });
  await rpc(state, "update_board", { board, icon: "rocket", color: "#12ab34" });
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/unified?q=Prepare+release`);
  const card = page.locator(`article[data-task="${item.id}"]`);
  await expect(card.getByTestId("board-chip").locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
  await page.getByRole("button", { name: "List", exact: true }).click();
  const row = page.locator(`[data-testid="grouped-row"][data-task="${item.id}"]`);
  await expect(row.getByTestId("board-chip").locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
  await page.keyboard.press("ControlOrMeta+k");
  await page.getByTestId("palette-input").fill(board);
  const hit = page.getByTestId("palette-result").filter({ hasText: board });
  await expect(hit.locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
  await expect(hit.locator(".entity-icon path")).toHaveCount(4);
});

test("an Inbox reference omits the identity of an unavailable board", async ({ page }) => {
  const state = readState();
  const viewer = await newAgent(state, "reader", "human");
  const board = await createBoard(state, "delivery");
  const other = await createBoard(state, "operations", { name: "Operations" });
  await joinBoard(state, board, viewer);
  await joinBoard(state, other, viewer);
  const { item } = await createTask(state, other, "Prepare cluster", { subscribers: [viewer.agent.name] });
  await rpc(state, "update_board", { board: other, icon: "rocket", color: "#12ab34" });
  await rpc(state, "add_comment", { item: item.id, body: "Ready" });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "get_board" && params.board === item.board_id) {
      return route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board not found" } } });
    }
    return route.fallback();
  });
  await authorize(page, state, viewer);
  await page.goto(boardUrl(state, board));
  await page.getByTestId("inbox-toggle").click();
  const row = page.getByTestId("inbox-item").filter({ hasText: "Prepare cluster" });
  await expect(row.locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
  await row.click();
  await expect(page.getByTestId("inbox-ref")).toHaveAttribute("href", new RegExp(item.board_id));
  await page.getByTestId("inbox-back").click();
  await expect(row).not.toContainText(other);
  await expect(row.locator(".inbox-subject")).not.toHaveAttribute("title", new RegExp(other));
  await expect(row.locator(".entity-icon")).toHaveCount(0);
});
