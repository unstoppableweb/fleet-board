import { test, expect } from "../backstop";
import { createBoard, createTask, openBoard, readState } from "../helpers";

test("navigate boards and owned tasks with the rail and drawer", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const first = await createBoard(state, "nav-first");
  const second = await createBoard(state, "nav-second");
  const { item } = await createTask(state, second, "Open my task", { owner: state.agent.name });
  await openBoard(page, state, first);
  const nav = page.getByTestId("left-nav");
  const current = nav.locator('[aria-current="page"]');
  await expect(current).toHaveText("Tasks");
  await page.keyboard.press("[");
  await expect(current).toBeFocused();
  const board = nav.locator(`[data-testid="nav-board"][data-slug="${second}"]`);
  await board.click();
  await board.locator("..").getByRole("link", { name: "Projects" }).click();
  await expect(page).toHaveURL(new RegExp(`#/b/${second}/projects$`));
  await expect(current).toHaveText("Projects");

  await nav.getByRole("link", { name: "My tasks" }).click();
  await expect(page).toHaveURL(/#\/mine$/);
  await page.getByTestId("board-filter-toggle").click();
  await page.locator(`[data-testid="board-filter-menu"] [data-board="${second}"]`).click();
  await page.keyboard.press("Escape");
  await page.locator(`article.card[data-ref="${second}#${item.number}"] .card-title`).click();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page");
  await expect(nav).toBeHidden();
  await page.keyboard.press("Escape");
  await expect(page).toHaveURL(/#\/mine$/);
  await expect(nav).toBeVisible();

  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole("button", { name: "Open navigation" })).toBeVisible();
  await page.keyboard.press("[");
  const drawer = page.getByRole("dialog", { name: "Navigation" });
  await expect(current).toBeFocused();
  await drawer.getByRole("link", { name: "All tasks" }).click();
  await expect(page).toHaveURL(/#\/unified$/);
  await expect(drawer).toHaveCount(0);
  await page.setViewportSize({ width: 1280, height: 844 });
  await expect(current).toHaveText("All tasks");
  await expect(nav).toBeVisible();
});
