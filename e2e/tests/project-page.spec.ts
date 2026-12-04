// The project page: one path through the surface (its tabs in the address,
// progress and assignees from the project's tasks, a task opened from the
// Tasks tab).
import { expect, test } from "@playwright/test";
import { authorize, boardUrl, createBoard, newAgent, readState, seedProject } from "../helpers";

test("a project page keeps its tab in the address, counts its tasks, draws the burndown and opens a task from the Tasks tab", async ({ page }) => {
  test.setTimeout(90_000);
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const board = await createBoard(state, "launch");
  const owners = [await newAgent(state, "ada"), await newAgent(state, "kai"), await newAgent(state, "lin")];
  const { project, tasks } = await seedProject(state, board, owners);
  const address = `${boardUrl(state, board, "project")}/i/${project.item.number}`;
  await authorize(page, state);
  await page.goto(address);
  const panel = page.getByTestId("item-panel");
  const projectPage = page.getByTestId("project-page");
  await expect(panel).toHaveAttribute("data-layout", "page", { timeout: 15_000 });
  await expect(projectPage).toHaveAttribute("data-tab", "overview");

  // Overview: the counts are the data's, the burndown spans the creation day to the target date
  // (three weeks: 22 days), and the gutter names the owner the Lead.
  await expect(page.getByTestId("progress-scope")).toHaveText("24");
  await expect(page.getByTestId("progress-started")).toHaveText("6");
  await expect(page.getByTestId("progress-completed")).toHaveText("7");
  await expect(page.getByTestId("burndown")).toHaveAttribute("data-points", "22");
  expect((await page.getByTestId("burndown-scope").getAttribute("points"))?.split(" ")).toHaveLength(22);
  expect((await page.getByTestId("burndown").locator("svg").boundingBox())?.height ?? 0).toBeGreaterThan(40);
  await expect(page.getByTestId("page-gutter").locator('label[for="owner-picker"]')).toHaveText("Lead");
  const assignees = page.getByTestId("assignee-row");
  await expect(assignees).toHaveCount(4);
  await expect(assignees.last()).toHaveAttribute("data-agent", "none");
  await expect(assignees.last()).toContainText("3");

  // Activity: the project's comment threads and task activity have separate rows.
  await page.getByRole("tab", { name: "Activity" }).click();
  await expect(page).toHaveURL(new RegExp(`/projects/i/${project.item.number}/activity$`));
  await expect(projectPage).toHaveAttribute("data-tab", "activity");
  await expect(projectPage.getByTestId("item-title")).toBeVisible();
  const feed = page.getByTestId("project-activity");
  await expect(feed).toHaveAttribute("data-loaded", "true");
  await expect(feed.getByTestId("activity-comment")).toHaveCount(1);
  const activity = page.getByTestId("project-activity-tab");
  await expect(activity.getByRole("heading", { name: "Project activity 2 comments" })).toBeVisible();
  await expect(activity.getByTestId("comment")).toHaveCount(2);
  await expect(activity.getByTestId("comment").first()).toBeVisible();
  await expect(activity.getByTestId("comment-form")).toBeVisible();

  // Tasks, by the arrow key: its own address, which a reload keeps; the groups in board order with their counts.
  const historyLength = await page.evaluate(() => history.length);
  await page.keyboard.press("ArrowRight");
  await expect(page).toHaveURL(new RegExp(`/projects/i/${project.item.number}/tasks$`));
  expect(await page.evaluate(() => history.length)).toBe(historyLength);
  await page.reload();
  await expect(projectPage).toHaveAttribute("data-tab", "tasks", { timeout: 15_000 });
  await expect(projectPage.getByTestId("item-title")).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`/projects/i/${project.item.number}/tasks$`));
  const counts = page.getByTestId("project-tasks").getByTestId("grouped-count");
  await expect(counts).toHaveText(["6", "5", "4", "2", "7"]);

  // An assignee row opens the Tasks tab filtered to that owner.
  await page.getByRole("tab", { name: "Overview" }).click();
  await expect(projectPage).toHaveAttribute("data-tab", "overview");
  await page.locator('[data-testid="assignee-row"][data-agent="none"]').click();
  await expect(projectPage).toHaveAttribute("data-tab", "tasks");
  await expect(page.getByTestId("project-tasks").getByTestId("grouped-row")).toHaveCount(3);
  await page.getByTestId("tasks-owner-clear").click();
  await expect(page.getByTestId("project-tasks").getByTestId("grouped-row")).toHaveCount(24);

  // A row opens its task's page.
  const first = tasks[0].item;
  await page.locator(`[data-testid="grouped-row"][data-ref="#${first.number}"]`).click();
  await expect(page).toHaveURL(new RegExp(`/b/${board}/i/${first.number}$`));
  await expect(panel).toHaveAttribute("data-item", String(first.number));
  await expect(panel).toHaveAttribute("data-layout", "page");
  await expect(panel.getByTestId("item-title")).toHaveText(first.title);
});
