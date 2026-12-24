import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { column, createBoard, createTask, getItem, openBoard, readState, rpc, waitForDrag } from "../helpers";

test.use({ viewport: { width: 1400, height: 700 } });

async function scrollColumn(page: Page, name: string, to: "top" | "bottom"): Promise<void> {
  await column(page, name)
    .locator("[data-scroll]")
    .evaluate((el, where) => {
      el.scrollTop = where === "top" ? 0 : el.scrollHeight;
    }, to);
}

test("a keyboard drag survives its card scrolling out of the window: Escape cancels, Space drops", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "kbdrag");
  const first = await createTask(state, board, "Keyboard drag source", { status: "Backlog" });
  const reference = `${board}#${first.item.number}`;
  for (let batch = 0; batch < 4; batch += 1) {
    await Promise.all(
      Array.from({ length: 10 }, (_, index) =>
        rpc(state, "create_item", { board, kind: "task", title: `Filler ${batch * 10 + index + 1}`, status: "Backlog" }),
      ),
    );
  }
  await openBoard(page, state, board);
  await expect(column(page, "Backlog").locator(".column-total")).toHaveAttribute("data-total", "41");
  const source = page.locator(`article.card[data-ref="${reference}"]`);
  const backlogId = await column(page, "Backlog").getAttribute("data-status");

  // Lift, scroll the column so the card leaves the window, lose focus, cancel.
  await waitForDrag(source);
  await source.focus();
  await page.keyboard.press("Shift+Space");
  await expect(source).toHaveClass(/lifted/);
  await scrollColumn(page, "Backlog", "bottom");
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${board}#3"]`)).toHaveCount(0);
  await expect(source, "the dragged card stays rendered outside the window").toHaveCount(1);
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await page.keyboard.press("Escape");
  await expect(page.locator(".drop-line")).toHaveCount(0);
  await expect(page.locator("article.card.lifted")).toHaveCount(0);
  expect((await getItem(state, reference)).item.status_id).toBe(backlogId);

  // Lift again, scroll it away, then move right and drop with Space.
  await scrollColumn(page, "Backlog", "top");
  await waitForDrag(source);
  await source.focus();
  await page.keyboard.press("Shift+Space");
  await expect(source).toHaveClass(/lifted/);
  await scrollColumn(page, "Backlog", "bottom");
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${board}#3"]`)).toHaveCount(0);
  await expect(source).toHaveCount(1);
  await page.keyboard.press("ArrowRight");
  await expect(column(page, "Queued").locator(".drop-line")).toHaveCount(1);
  await page.keyboard.press("Space");

  const moved = column(page, "Queued").locator(`article.card[data-ref="${reference}"]`);
  await expect(moved).toBeVisible();
  await expect(moved).not.toHaveClass(/pending/);
  const queuedId = await column(page, "Queued").getAttribute("data-status");
  expect((await getItem(state, reference)).item.status_id).toBe(queuedId);
  await expect(column(page, "Backlog").locator(".column-total")).toHaveAttribute("data-total", "40");
});

test("a keyboard drop below the loaded range of a column leaves the focus on that column", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "kbdrop");
  const source = await createTask(state, board, "Keyboard drop source", { status: "Backlog" });
  const reference = `${board}#${source.item.number}`;
  // More tasks than one page of the Queued column: the column has a further page.
  for (let batch = 0; batch < 5; batch += 1) {
    await Promise.all(
      Array.from({ length: 11 }, (_, index) =>
        rpc(state, "create_item", { board, kind: "task", title: `Queued ${batch * 11 + index + 1}`, status: "Queued" }),
      ),
    );
  }
  await openBoard(page, state, board);
  await expect(column(page, "Queued").locator(".column-total")).toHaveAttribute("data-total", "55");
  await expect(column(page, "Queued").locator(".column-more")).toHaveCount(1);
  const card = page.locator(`article.card[data-ref="${reference}"]`);

  // Lift, move to the Queued column, go to the end of its loaded cards, and drop.
  await waitForDrag(card);
  await card.focus();
  await page.keyboard.press("Shift+Space");
  await expect(card).toHaveClass(/lifted/);
  await page.keyboard.press("ArrowRight");
  for (let step = 0; step < 55; step += 1) await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Space");

  // The card lies below the loaded range, so the column does not show it until a page covers it; the focus stays in the column.
  const queuedId = await column(page, "Queued").getAttribute("data-status");
  await expect.poll(async () => (await getItem(state, reference)).item.status_id).toBe(queuedId);
  await expect(page.locator('section.column[data-status-name="Queued"]:focus-within')).toHaveCount(1);
  // The page that covers the card brings it into the column.
  await scrollColumn(page, "Queued", "bottom");
  await expect(column(page, "Queued").locator(`article.card[data-ref="${reference}"]`)).toHaveCount(1);
});
