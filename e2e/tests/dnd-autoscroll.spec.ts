import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { column, createBoard, createTask, getItem, openBoard, readState, waitForDrag } from "../helpers";

// Narrow enough that the six columns overflow the board sideways.
test.use({ viewport: { width: 900, height: 700 } });

/** The column a drop at (x, y) belongs to: the nearest one horizontally, as the DnD module decides. */
async function columnAt(page: Page, x: number): Promise<string | null> {
  return page.evaluate((px) => {
    let best: { name: string; distance: number } | null = null;
    for (const el of document.querySelectorAll<HTMLElement>("section.column")) {
      const rect = el.getBoundingClientRect();
      const distance = px < rect.left ? rect.left - px : px > rect.right ? px - rect.right : 0;
      if (!best || distance < best.distance) best = { name: el.dataset.statusName ?? "", distance };
    }
    return best?.name ?? null;
  }, x);
}

test("drops into the column under the pointer after the board auto-scrolls sideways", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "autoscroll");
  const created = await createTask(state, board, "Auto-scroll drag source", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  await openBoard(page, state, board);

  const boardArea = page.locator("main.board");
  const overflow = await boardArea.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(overflow, "the board overflows sideways at this width").toBeGreaterThan(200);
  expect(await boardArea.evaluate((el) => el.scrollLeft)).toBe(0);

  const card = page.locator(`article.card[data-ref="${reference}"]`);
  await waitForDrag(card);
  const source = await card.boundingBox();
  const area = await boardArea.boundingBox();
  if (!source || !area) throw new Error("could not measure the card or the board");
  const x = area.x + area.width - 20;
  const y = source.y + source.height / 2 + 40;

  await page.mouse.move(source.x + source.width / 2, source.y + source.height / 2);
  await page.mouse.down();
  await page.mouse.move(source.x + source.width / 2 + 10, source.y + source.height / 2 + 8, { steps: 3 });
  await page.mouse.move(x, y, { steps: 12 });
  const before = await columnAt(page, x);

  // Hold still at the right edge: the board scrolls to its end under the pointer.
  await expect.poll(() => boardArea.evaluate((el) => el.scrollWidth - el.clientWidth - el.scrollLeft), { timeout: 10_000 }).toBeLessThan(1);
  const after = await columnAt(page, x);
  expect(after).toBe("Done");
  expect(after).not.toBe(before);
  // The drop target followed the scroll before any further pointer event.
  await expect(column(page, "Done").locator(".drop-line")).toHaveCount(1);
  await expect(page.locator(".drop-line")).toHaveCount(1);

  await page.mouse.up();
  const moved = column(page, "Done").locator(`article.card[data-ref="${reference}"]`);
  await expect(moved).toBeVisible();
  await expect(moved).not.toHaveClass(/pending/);
  const serverTask = await getItem(state, reference);
  expect(serverTask.item.status_id).toBe(await column(page, "Done").getAttribute("data-status"));
});
