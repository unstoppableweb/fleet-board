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

test("following a current-board link from Inbox keeps the typed search and label filter", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery");
  const { label } = await rpc(state, "create_label", { board, name: "bug" });
  const { item } = await createTask(state, board, "Prepare release", { labels: ["bug"] });
  const other = await newAgent(state, "sender");
  await joinBoard(state, board, other);
  await rpc(state, "add_comment", { item: item.id, body: "Ready for review" }, other);

  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  const search = page.getByTestId("board-search");
  const labelFilter = page.getByTestId("label-filter");
  await search.fill("Prepare");
  await expect(page).toHaveURL(/\?q=Prepare$/);
  await labelFilter.selectOption(label.id);
  await expect(labelFilter).toHaveValue(label.id);

  await page.getByTestId("inbox-toggle").click();
  await page.getByTestId("inbox-item").filter({ hasText: "Prepare release" }).click();
  await page.getByTestId("inbox-ref").click();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-loaded", "true");
  await expect(page.getByTestId("item-panel").getByTestId("item-title")).toHaveText("Prepare release");
  await expect(search).toHaveValue("Prepare");
  await expect(labelFilter).toHaveValue(label.id);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/i/${item.number}\\?q=Prepare$`));
});
