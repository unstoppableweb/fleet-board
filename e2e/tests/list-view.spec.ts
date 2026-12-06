import { expect, test } from "../backstop";
import { createBoard, createTask, openBoard, readState } from "../helpers";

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
