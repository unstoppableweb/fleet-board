// The project page: one path through the surface (its tabs in the address,
// progress and assignees from the project's tasks, a task opened from the
// Tasks tab).
import { expect, test } from "@playwright/test";
import { authorize, boardUrl, createBoard, newAgent, readState, rpc, seedProject } from "../helpers";

test("a project page keeps its tab in the address, counts its tasks, draws the burndown and opens a task from the Tasks tab", async ({ page }) => {
  test.setTimeout(90_000);
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const board = await createBoard(state, "launch");
  const owners = [await newAgent(state, "ada", "agent", "Release team"), await newAgent(state, "kai", "agent", "Release team"), await newAgent(state, "lin")];
  const { project, tasks } = await seedProject(state, board, owners);
  const first = tasks[0].item;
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
  const gutter = page.getByTestId("page-gutter");
  await expect(gutter.getByTestId("owner-picker")).toHaveAccessibleName(/^Lead:/);
  await expect(gutter.getByTestId("item-board")).toHaveAttribute("href", new URL(boardUrl(state, board, "project")).hash);
  const assignees = page.getByTestId("assignee-row");
  await expect(assignees).toHaveCount(4);
  for (const { agent } of owners.slice(0, 2)) {
    await expect(assignees.filter({ hasText: `Release team (@${agent.name})` })).toHaveCount(1);
  }
  await expect(assignees.last()).toHaveAttribute("data-agent", "none");
  await expect(assignees.last()).toContainText("3");

  // Activity: the project's comment threads and task activity have separate rows.
  let taskActivityReads = 0;
  page.on("request", (request) => {
    if (!request.url().endsWith("/api/v1/rpc")) return;
    const body = request.postDataJSON();
    if (body?.method === "activity" && body.params?.project === project.item.id) taskActivityReads += 1;
  });
  await page.getByRole("tab", { name: "Activity" }).click();
  await expect(page).toHaveURL(new RegExp(`/projects/i/${project.item.number}/activity$`));
  await expect(projectPage).toHaveAttribute("data-tab", "activity");
  await expect(projectPage.getByTestId("item-title")).toBeVisible();
  await expect(projectPage.getByTestId("project-progress")).toBeVisible();
  const feed = page.getByTestId("project-activity");
  await expect(feed).toHaveAttribute("data-loaded", "true");
  await expect(feed.getByRole("heading", { name: "Task Activity", exact: true })).toBeVisible();
  const entries = feed.getByTestId("activity-entry");
  await expect(entries.first()).toHaveAttribute("data-kind", "item_created");
  await expect(entries.last()).toHaveAttribute("data-kind", "comment_added");
  const commentRow = feed.locator('[data-kind="comment_added"]');
  await expect(commentRow).toHaveCount(1);
  await expect(commentRow.getByText(`@${owners[1].agent.name}`, { exact: true })).toBeVisible();
  await expect(commentRow.getByText("commented", { exact: true })).toBeVisible();
  const taskLink = commentRow.getByRole("link", { name: `#${first.number} ${first.title}`, exact: true });
  await expect(taskLink).toHaveAttribute("href", `#/b/${board}/i/${first.number}`);
  await expect(taskLink).toHaveText(`#${first.number}`);
  await expect(commentRow.locator("time")).toBeVisible();
  await expect(commentRow).not.toContainText("Waiting on the store review guidelines.");
  await expect(commentRow).not.toContainText(first.title);
  const activity = page.getByTestId("project-activity-tab");
  await expect(activity.getByRole("heading", { name: "Project activity 2 comments" })).toBeVisible();
  await expect(activity.getByTestId("comment")).toHaveCount(2);
  await expect(activity.getByTestId("comment").first()).toBeVisible();
  await expect(activity.getByTestId("comment-form")).toBeVisible();
  expect((await activity.getByTestId("feed").boundingBox())!.y).toBeLessThan((await activity.getByTestId("comment-form").boundingBox())!.y);

  const reads = taskActivityReads;
  const taskComments = await rpc(state, "list_comments", { item: `${board}#${first.number}` }, owners[1]);
  await rpc(state, "delete_comment", { comment: taskComments.items[0].id }, owners[1]);
  await rpc(state, "add_comment", { item: `${board}#${project.item.number}`, body: "The project checklist is ready." }, owners[0]);
  await expect(activity.getByTestId("comment-count")).toHaveText("3");
  expect(taskActivityReads).toBe(reads);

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
  await page.locator(`[data-testid="grouped-row"][data-ref="#${first.number}"]`).click();
  await expect(page).toHaveURL(new RegExp(`/b/${board}/i/${first.number}$`));
  await expect(panel).toHaveAttribute("data-item", String(first.number));
  await expect(panel).toHaveAttribute("data-layout", "page");
  await expect(panel.getByTestId("item-title")).toHaveText(first.title);

  await test.step("Open the side panel as a full page", async () => {
    await panel.press("Escape");
    await expect(panel).toHaveCount(0);
    await page.locator(`article.card[data-ref="${board}#${first.number}"]`).press("Space");
    await expect(panel).toHaveAttribute("data-layout", "peek");
    await panel.getByRole("button", { name: "Open as full page" }).click();
    await expect(panel).toHaveAttribute("data-layout", "page");
  });
});

test("a project page shows milestones with server counts and updates live", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const board = await createBoard(state, "proj-ms");
  const project = await rpc(state, "create_item", { board, kind: "project", title: "Release 2.0", status: "Active" });
  const m1 = await rpc(state, "create_project_milestone", { project: project.item.id, name: "Beta launch" });
  const m2 = await rpc(state, "create_project_milestone", { project: project.item.id, name: "GA" });
  const t1 = await rpc(state, "create_item", { board, kind: "task", title: "Cut beta", status: "Done", project: project.item.id });
  const t2 = await rpc(state, "create_item", { board, kind: "task", title: "Verify beta", status: "Queued", project: project.item.id });
  await rpc(state, "create_item", { board, kind: "task", title: "Unassigned cleanup", status: "Backlog", project: project.item.id });
  await rpc(state, "set_task_milestone", { task: t1.item.id, project: project.item.id, milestone: m1.milestone.id });
  await rpc(state, "set_task_milestone", { task: t2.item.id, project: project.item.id, milestone: m1.milestone.id });

  await authorize(page, state);
  await page.goto(`${boardUrl(state, board, "project")}/i/${project.item.number}`);
  const section = page.getByTestId("project-milestones");
  await expect(section).toBeVisible({ timeout: 15_000 });
  await expect(section).toHaveAttribute("data-loaded", "true");

  const rows = section.getByTestId("project-milestone-row");
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(0)).toContainText("Beta launch");
  await expect(rows.nth(0).getByTestId("project-milestone-count")).toHaveText("1/2");
  await expect(rows.nth(0).getByTestId("project-milestone-percent")).toHaveText("50%");
  await expect(rows.nth(1)).toContainText("GA");
  await expect(rows.nth(1).getByTestId("project-milestone-count")).toHaveText("0/0");
  await expect(rows.nth(1).getByTestId("project-milestone-percent")).toHaveText("0%");

  const unassigned = section.getByTestId("project-milestone-unassigned");
  await expect(unassigned).toContainText("No milestone");
  await expect(unassigned.getByTestId("project-milestone-count")).toHaveText("0/1");
  await expect(unassigned.getByTestId("project-milestone-percent")).toHaveText("0%");
  await expect(section.locator("button, a")).toHaveCount(0);

  await rpc(state, "move_item", { item: t2.item.id, to: { status: "Done" } });
  await expect(rows.nth(0).getByTestId("project-milestone-count")).toHaveText("2/2");
  await expect(rows.nth(0).getByTestId("project-milestone-percent")).toHaveText("100%");
  await expect(rows.nth(0)).toHaveAttribute("data-done", "true");

  await rpc(state, "rename_project_milestone", { project: project.item.id, milestone: m2.milestone.id, name: "General availability" });
  await expect(rows.nth(1)).toContainText("General availability");
});
