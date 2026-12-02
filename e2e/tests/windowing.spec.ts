import { test, expect } from "../backstop";
import { column, createBoard, openBoard, readState, rpc } from "../helpers";

test("windows a 500-task column and pages to its final card", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "large");
  for (let start = 1; start <= 500; start += 25) {
    const end = Math.min(start + 25, 501);
    await Promise.all(Array.from({ length: end - start }, (_, offset) => {
      const number = start + offset;
      return rpc(state, "create_item", {
        board,
        kind: "task",
        title: `Windowed task ${String(number).padStart(3, "0")}`,
        status: "Backlog",
      });
    }));
  }

  await openBoard(page, state, board);
  const backlog = column(page, "Backlog");
  const scroll = backlog.locator("[data-scroll]");
  const space = backlog.locator("[data-space]");
  await expect(backlog.locator(".column-total")).toHaveAttribute("data-total", "500");
  await expect.poll(() => page.locator("article.card").count()).toBeLessThanOrEqual(60);

  const lastCard = page.locator(`article.card[data-ref="${board}#500"]`);
  for (let pageNumber = 0; pageNumber < 12 && await lastCard.count() === 0; pageNumber += 1) {
    const previousHeight = await space.evaluate((element) => element.getBoundingClientRect().height);
    await scroll.evaluate((element) => { element.scrollTop = element.scrollHeight; });
    await expect.poll(async () => {
      if (await lastCard.count() > 0) return true;
      const newHeight = await space.evaluate((element) => element.getBoundingClientRect().height);
      return newHeight > previousHeight;
    }, { timeout: 10_000 }).toBe(true);
    await expect.poll(() => page.locator("article.card").count()).toBeLessThanOrEqual(60);
  }

  await expect(lastCard).toBeVisible();
  await expect.poll(() => page.locator("article.card").count()).toBeLessThanOrEqual(60);
});
