import { expect, test } from "../backstop";
import { authorize, createBoard, createTask, openBoard, readState, rpc, uniqueSlug } from "../helpers";

test("switches to list, collapses a group and opens the selected task page", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "list-view");
  await createTask(state, board, "Draft the release notes", { status: "Backlog" });
  const first = await createTask(state, board, "Review the draft", { status: "Queued" });
  await createTask(state, board, "Publish the notes", { status: "In Progress" });
  await openBoard(page, state, board);
  await page.getByRole("button", { name: "List", exact: true }).click();
  const list = page.getByTestId("list-view");
  const backlog = list.getByRole("region", { name: "Backlog" });
  const toggle = backlog.getByTestId("grouped-toggle");
  await expect(backlog.getByTestId("grouped-row")).toBeVisible();
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-expanded", "false");
  await expect(backlog.getByTestId("grouped-row")).toHaveCount(0);

  const rows = list.getByRole("row");
  await page.keyboard.press("j");
  await expect(rows.first()).toHaveAttribute("aria-selected", "true");
  await page.keyboard.press("j");
  await expect(rows.last()).toHaveAttribute("aria-selected", "true");
  await page.keyboard.press("k");
  await expect(rows.first()).toHaveAttribute("aria-selected", "true");
  await page.keyboard.press("Enter");
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-layout", "page");
  await expect(panel).toHaveAttribute("data-item", String(first.item.number));
});

test("unified view switches between board and list, keeps filters, preserves an open peek and restores focus", async ({ page }) => {
  const state = readState();
  const alpha = await createBoard(state, "unified-list-a");
  const beta = uniqueSlug("unified-list-b");
  await rpc(state, "create_board", {
    slug: beta,
    name: "Beta unified list",
    task_statuses: [
      { name: "Todo", category: "queued" },
      { name: "Doing", category: "active" },
      { name: "Shipped", category: "done" },
    ],
  });
  const a = await createTask(state, alpha, "Shared needle alpha", { status: "Queued" });
  const b = await createTask(state, beta, "Shared needle beta", { status: "Todo" });
  await createTask(state, alpha, "Hidden unrelated", { status: "Queued" });

  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/unified`);
  await expect(page.getByTestId("unified")).toBeVisible();
  await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  const toggle = page.getByTestId("board-filter-toggle");
  const menu = page.locator('[data-testid="board-filter-menu"] [role="menu"]');
  await toggle.click();
  await expect(menu).toContainText("All boards");
  await page.keyboard.type("unified-list-");
  await menu.locator(`[role="menuitemcheckbox"][data-board="${alpha}"]`).click();
  await menu.locator(`[role="menuitemcheckbox"][data-board="${beta}"]`).click();
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");

  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method !== "query_items") return route.continue();
    if (params.after) return route.fulfill({ status: 400, json: { ok: false, error: { code: "invalid_filter", message: "Page failed" } } });
    const response = await route.fetch();
    const json = await response.json();
    const queued = json.result.groups.find((group: { key: string }) => group.key === "queued");
    queued.next = "page-two";
    await route.fulfill({ response, json });
  });
  await page.getByTestId("board-search").fill("Shared needle");
  await expect(page).toHaveURL(/#\/unified\?q=Shared\+needle$/);
  await expect(page.locator('section[data-status="queued"]').getByTestId("page-error")).toBeVisible();
  await page.locator(`article.card[data-ref="${alpha}#${a.item.number}"]`).focus();
  await page.keyboard.press("v");

  const list = page.getByTestId("list-view");
  const queued = list.locator('section[data-status="queued"]');
  const betaRow = queued.locator(`a.grouped-row[data-task="${b.item.id}"]`);
  await expect(queued.getByTestId("grouped-count")).toHaveText("2/3");
  await expect(betaRow.getByTestId("board-chip")).toHaveText(beta);
  await expect(betaRow.getByTestId("status-note")).toHaveText("Todo");
  await expect(page).toHaveURL(/#\/unified\?q=Shared\+needle$/);

  await page.keyboard.press("j");
  await page.keyboard.press("j");
  await expect(betaRow).toBeFocused();
  await page.keyboard.press(" ");
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-layout", "peek");
  await expect(panel.getByTestId("item-title")).toHaveText("Shared needle beta");

  await page.keyboard.press("v");
  await expect(list).toHaveCount(0);
  await expect(panel).toHaveAttribute("data-layout", "peek");
  await page.keyboard.press("v");
  await expect(list).toBeVisible();
  await expect(panel).toHaveAttribute("data-layout", "peek");

  await panel.focus();
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
  await expect(page).toHaveURL(/#\/unified\?q=Shared\+needle$/);
  await expect(betaRow).toBeFocused();

  const loadMore = queued.getByRole("button", { name: "Load more" });
  await expect(queued.getByRole("button", { name: "Retry" })).toBeVisible();
  await rpc(state, "update_item", { item: `${beta}#${b.item.number}`, title: "Shared needle updated" });
  await expect(loadMore).toBeVisible();
  await expect(queued.getByTestId("page-error")).toHaveCount(0);
});
