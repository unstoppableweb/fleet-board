// The left nav: one path through the surface.
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, readState } from "../helpers";

test("the left nav lists boards, opens one, stays off the task page and keeps `[` collapsed over a reload", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const first = await createBoard(state, "nav-first");
  const second = await createBoard(state, "nav-second");
  await createTask(state, second, "Open me");
  await authorize(page, state);
  await page.goto(boardUrl(state, first));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });

  // Each readable board, the current one marked.
  const nav = page.getByTestId("left-nav");
  const toggle = page.locator(".topbar .nav-toggle");
  await expect(toggle).toHaveAccessibleName("Hide navigation");
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  const row = (slug: string) => nav.locator(`[data-testid="nav-board"][data-slug="${slug}"]`);
  await expect(row(first)).toHaveAttribute("aria-current", "page");
  await expect(row(second)).not.toHaveAttribute("aria-current", "page");

  // A row opens its board.
  await row(second).click();
  await expect(page).toHaveURL(new RegExp(`#/b/${second}$`));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await expect(row(second)).toHaveAttribute("aria-current", "page");

  // The full task page has no nav; closing it brings the nav back.
  await page.locator("article.card .card-title").first().click();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page");
  await expect(nav).toBeHidden();
  await expect(toggle).toBeHidden();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("item-panel")).toHaveCount(0);
  await expect(nav).toBeVisible();

  // `[` hides it and returns focus; a reload keeps it hidden.
  await row(second).focus();
  await page.keyboard.press("[");
  await expect(nav).toBeHidden();
  await expect(toggle).toBeFocused();
  await page.reload();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(toggle).toBeVisible();
  await expect(nav).toBeHidden();
  await expect(toggle).toHaveAccessibleName("Show navigation");
  await expect(toggle).toHaveAttribute("aria-expanded", "false");
  await page.keyboard.press("ControlOrMeta+b");
  await expect(nav).toBeVisible();
  await expect(toggle).toHaveAccessibleName("Hide navigation");
  await toggle.click();
  await expect(nav).toBeHidden();
  await expect(toggle).toHaveAccessibleName("Show navigation");
  await toggle.click();
  await expect(nav).toBeVisible();
  await expect(toggle).toHaveAccessibleName("Hide navigation");
});
