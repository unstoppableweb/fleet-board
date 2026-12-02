import { test, expect } from "../backstop";
import { column, createBoard, createTask, openBoard, readState, rpc, uniqueSlug } from "../helpers";

test("follows a board rename live and keeps working under the new slug", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "rename");
  await openBoard(page, state, board);
  const renamed = uniqueSlug("renamed");
  await rpc(state, "update_board", { board, slug: renamed });
  await expect(page.locator(".board-slug")).toHaveText(renamed);
  await expect.poll(() => new URL(page.url()).hash).toBe(`#/b/${renamed}`);
  const created = await createTask(state, renamed, "After the rename", { status: "Queued" });
  const reference = `${renamed}#${created.item.number}`;
  await expect(column(page, "Queued").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  // A reload resolves the new slug from the updated address bar.
  await page.reload();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await expect(column(page, "Queued").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
});

test("shows a deleted board as deleted and stops following it", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delete");
  await createTask(state, board, "Doomed", { status: "Backlog" });
  await openBoard(page, state, board);
  await rpc(state, "delete_board", { board });
  await expect(page.locator('[data-testid="board-deleted"]')).toBeVisible();
  await expect(page.locator("article.card")).toHaveCount(0);
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "offline");
});
