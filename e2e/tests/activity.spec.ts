import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createProjectItem, createTask, joinBoard, newAgent, openBoard, openFeedGroups, readState, rpc, type E2EState } from "../helpers";
import type { Credential } from "../rpc";

// Activity history (phase 01): the item panel's activity feed (history
// entries with their values, comments interleaved by time, the description
// diff and its purge) and the board activity panel (kind filter, paging,
// live). Each test makes its own board; other agents act over RPC.

const itemPanel = (page: Page) => page.locator('[data-testid="item-panel"]');
const activityPanel = (page: Page) => page.locator('[data-testid="activity-panel"]');

async function openItem(page: Page, state: E2EState, board: string, number: number, as?: Credential): Promise<void> {
  await authorize(page, state, as);
  await page.goto(`${boardUrl(state, board)}/i/${number}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
}

/** Fails the test on any page error or CSP violation. */
function watchErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));
  page.on("console", (message) => {
    if (message.type() === "error") errors.push(`console: ${message.text()}`);
  });
  return errors;
}

/** Each feed row as `comment` or its event kind, in order. */
async function feedKinds(page: Page): Promise<string[]> {
  return itemPanel(page)
    .locator('[data-testid="feed"] > li')
    .evaluateAll((rows) => rows.map((row) => (row.getAttribute("data-testid") === "comment" ? "comment" : row.getAttribute("data-kind") ?? "?")));
}

type ActivityPage = { items: Array<{ seq: number; kind: string }>; next?: string };

/** Every entry `activity` returns for the board (all pages), newest first. */
async function allActivity(state: E2EState, board: string, kinds?: string[]): Promise<Array<{ seq: number; kind: string }>> {
  const out: Array<{ seq: number; kind: string }> = [];
  let after: string | undefined;
  do {
    const page = (await rpc(state, "activity", { board, limit: 200, ...(kinds ? { kinds } : {}), ...(after ? { after } : {}) })) as ActivityPage;
    // Counters are bookkeeping: the panel leaves them out.
    out.push(...page.items.filter((item) => item.kind !== "item_counters"));
    after = page.next;
  } while (after);
  return out;
}

test("the item panel's activity feed shows each change with its values, comments interleaved by time", async ({ page }) => {
  test.setTimeout(90_000);
  const errors = watchErrors(page);
  const state = readState();
  const board = await createBoard(state, "feed");
  const builder = await newAgent(state, "feed-builder");
  const other = await newAgent(state, "feed-other");
  await joinBoard(state, board, builder);
  await joinBoard(state, board, other);
  const alpha = await createProjectItem(state, board, "Alpha");
  const beta = await createProjectItem(state, board, "Beta");
  const created = await createTask(state, board, "Feed me", { status: "Backlog", labels: ["feature"], create_missing: true, project: `${board}#${alpha.item.number}` });
  const ref = `${board}#${created.item.number}`;

  await rpc(state, "move_item", { item: ref, to: { status: "In Progress" }, message: "Starting **now**." }, builder);
  await rpc(state, "update_item", { item: ref, add_labels: ["bug"], remove_labels: ["feature"], create_missing: true }, builder);
  await rpc(state, "add_comment", { item: ref, body: "Halfway there" }, builder);
  await rpc(state, "update_item", { item: ref, priority: "high" }, builder);
  await rpc(state, "update_item", { item: ref, title: "Feed me well" }, builder);
  await rpc(state, "update_item", { item: ref, project: `${board}#${beta.item.number}` }, builder);
  await rpc(state, "update_item", { item: ref, add_pull_requests: ["acme/api#7"] }, builder);
  await rpc(state, "update_item", { item: ref, remove_pull_requests: ["acme/api#7"] }, builder);
  await rpc(state, "set_owner", { item: ref, owner: other.agent.id }, builder);
  await rpc(state, "claim_item", { item: ref, steal: true }, builder);

  await openItem(page, state, board, created.item.number);
  // The feed collapses runs of events: open them to read each change.
  await openFeedGroups(page);
  const panel = itemPanel(page);
  const entry = (kind: string, text: string) => panel.locator(`[data-testid="history-entry"][data-kind="${kind}"]`, { hasText: text });

  const moved = panel.locator('[data-testid="history-entry"][data-kind="item_moved"]');
  await expect(moved).toHaveCount(1);
  await expect(moved).toContainText(builder.agent.name);
  await expect(moved).toContainText("Backlog → In Progress");
  await expect(moved.locator('[data-testid="status-chip"]')).toHaveText(["Backlog", "In Progress"]);
  await expect(moved.locator('[data-testid="history-message"] strong')).toHaveText("now");

  const labels = entry("item_updated", "labels");
  await expect(labels.locator('[data-testid="label-chip"][data-sign="+"]')).toHaveText("+bug");
  await expect(labels.locator('[data-testid="label-chip"][data-sign="-"]')).toHaveText("−feature");
  await expect(entry("item_updated", "priority")).toContainText("priority None → High");
  await expect(entry("item_updated", "renamed")).toContainText("renamed from Feed me to Feed me well");
  const project = entry("item_updated", "project");
  await expect(project).toContainText(`moved from project #${alpha.item.number} Alpha to #${beta.item.number} Beta`);
  await expect(project.locator('[data-testid="act-item"]')).toHaveCount(2);
  await expect(entry("item_updated", "+acme/api#7").locator('[data-testid="pr-chip"]')).toHaveText("acme/api#7");
  await expect(entry("item_updated", "−acme/api#7")).toHaveCount(1);
  await expect(panel.locator('[data-testid="history-entry"][data-kind="owner_changed"]')).toContainText(`owner none → @${other.agent.name}`);
  await expect(panel.locator('[data-testid="history-entry"][data-kind="item_claimed"]')).toContainText(`owner @${other.agent.name} → @${builder.agent.name}`);

  // The comment sits between the label change and the priority change, by time.
  const kinds = await feedKinds(page);
  expect(kinds[0]).toBe("item_created");
  const comment = kinds.indexOf("comment");
  expect(comment).toBeGreaterThan(kinds.indexOf("item_moved"));
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(1);
  const rows = panel.locator('[data-testid="feed"] > li');
  await expect(rows.nth(comment - 1)).toContainText("labels");
  await expect(rows.nth(comment + 1)).toContainText("priority");

  // Live: another agent's comment and change land at the end, in order.
  await rpc(state, "add_comment", { item: ref, body: "Live from the builder" }, builder);
  await rpc(state, "release_item", { item: ref }, builder);
  await expect(rows.last()).toHaveAttribute("data-kind", "item_released");
  await expect(rows.nth(-2)).toContainText("Live from the builder");

  // The signed-in human's own comment shows once: the optimistic entry is replaced by its event.
  await panel.locator('[data-testid="comment-text"]').fill("Mine, once");
  await panel.locator('[data-testid="comment-post"]').click();
  const mine = panel.locator('[data-testid="comment"]', { hasText: "Mine, once" });
  await expect(mine).toHaveCount(1);
  await expect(mine).toHaveAttribute("data-seq", /^\d+$/);
  await expect(mine).toHaveCount(1);
  expect(errors).toEqual([]);
});

test("description edited opens a line diff on demand; purge removes the older revisions", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "revisions");
  const builder = await newAgent(state, "rev-builder");
  await joinBoard(state, board, builder);
  const created = await createTask(state, board, "Edit me", { status: "Backlog" });
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "update_item", { item: ref, description: "line one\nline two" }, builder);
  await rpc(state, "update_item", { item: ref, description: "line one\nline 2\nline three" }, builder);

  await openItem(page, state, board, created.item.number);
  await openFeedGroups(page);
  const panel = itemPanel(page);
  const edits = panel.locator('[data-testid="history-entry"][data-kind="item_updated"]', { hasText: "description edited" });
  await expect(edits).toHaveCount(2);
  // Nothing is read until asked.
  await expect(panel.locator('[data-testid="revision-diff"]')).toHaveCount(0);

  await edits.last().locator('[data-testid="revision-toggle"]').click();
  const diff = edits.last().locator('[data-testid="revision-diff"]');
  await expect(diff).toBeVisible();
  await expect(diff.locator('[data-testid="diff-line"][data-op="del"]')).toHaveText(["− line two"]);
  await expect(diff.locator('[data-testid="diff-line"][data-op="add"]')).toHaveText(["+ line 2", "+ line three"]);
  await expect(diff.locator('[data-testid="diff-line"][data-op="same"]')).toHaveText(["  line one"]);

  // Purge, in two steps.
  await diff.locator('[data-testid="revisions-purge"]').click();
  await diff.locator('[data-testid="revisions-purge-confirm"]').click();
  await expect(diff.locator('[data-testid="revisions-purged"]')).toBeVisible();
  await diff.locator('[data-testid="revision-close"]').click();
  await expect(panel.locator('[data-testid="revision-diff"]')).toHaveCount(0);

  // The first revision is gone now.
  await edits.first().locator('[data-testid="revision-toggle"]').click();
  await expect(edits.first().locator('[data-testid="revision-error"]')).toContainText("no longer kept");
  // The current text is untouched.
  expect((await rpc(state, "get_item", { item: ref })).item.description).toBe("line one\nline 2\nline three");
});

test("the board activity panel filters by kind, pages older entries and stays live", async ({ page }) => {
  test.setTimeout(90_000);
  const errors = watchErrors(page);
  const state = readState();
  const board = await createBoard(state, "activity");
  const builder = await newAgent(state, "act-builder");
  await joinBoard(state, board, builder);
  // More than one page (50) of activity, a few hand-offs among them.
  for (let start = 1; start <= 54; start += 9) {
    await Promise.all(Array.from({ length: 9 }, (_, k) => createTask(state, board, `Task ${String(start + k).padStart(2, "0")}`, { status: "Backlog", creator_level: "none" })));
  }
  // Not subscribed as its creator: the human's claim below would otherwise
  // also end its subscription, an echo the panel hides.
  const handed = await createTask(state, board, "Handed over", { status: "Backlog", creator_level: "none" });
  const handedRef = `${board}#${handed.item.number}`;
  await rpc(state, "set_owner", { item: handedRef, owner: builder.agent.id });
  await rpc(state, "claim_item", { item: handedRef, steal: true });
  await rpc(state, "move_item", { item: handedRef, to: { status: "In Review" }, message: "Up for review." });

  await openBoard(page, state, board);
  await page.locator('[data-testid="activity-toggle"]').click();
  const panel = activityPanel(page);
  await expect(panel).toBeVisible();
  const entries = panel.locator('[data-testid="activity-entry"]');
  await expect(entries).toHaveCount(50);
  // Newest first.
  const seqs = await entries.evaluateAll((rows) => rows.map((row) => Number(row.getAttribute("data-seq"))));
  expect([...seqs].sort((a, b) => b - a)).toEqual(seqs);
  await expect(entries.first()).toHaveAttribute("data-kind", "item_moved");
  await expect(entries.first().locator('[data-testid="activity-item"]')).toHaveText(`#${handed.item.number} Handed over`);
  // The claim moved it to In Progress; the move's own status snapshots name both sides.
  await expect(entries.first()).toContainText("In Progress → In Review");
  await expect(entries.first().locator('[data-testid="history-message"]')).toHaveText("Up for review.");

  // Older pages, until the end.
  const total = (await allActivity(state, board)).length;
  expect(total).toBeGreaterThan(50);
  const older = panel.locator('[data-testid="activity-more"]');
  while ((await entries.count()) < total) {
    const before = await entries.count();
    await older.click();
    await expect.poll(() => entries.count()).toBeGreaterThan(before);
  }
  await expect(entries).toHaveCount(total);
  await expect(older).toHaveCount(0);

  // The hand-off filter: only owner changes.
  await panel.locator('[data-testid="activity-filter"][data-kind="handoff"]').click();
  await expect(panel.locator('[data-testid="activity-filter"][data-kind="handoff"]')).toHaveAttribute("aria-pressed", "true");
  const handoffs = await allActivity(state, board, ["handoff"]);
  expect(handoffs.length).toBeGreaterThanOrEqual(2);
  await expect(entries).toHaveCount(handoffs.length);
  const kinds = await entries.evaluateAll((rows) => rows.map((row) => row.getAttribute("data-kind")));
  for (const kind of kinds) expect(["item_claimed", "item_released", "owner_changed"]).toContain(kind);
  await expect(panel.locator('[data-testid="activity-entry"][data-kind="owner_changed"]')).toContainText(`@${builder.agent.name}`);

  // Live: a new hand-off shows at the top; a move does not pass the filter.
  await rpc(state, "release_item", { item: handedRef });
  await rpc(state, "move_item", { item: handedRef, to: { status: "Done" } });
  await expect(entries.first()).toHaveAttribute("data-kind", "item_released");
  await expect(entries).toHaveCount(handoffs.length + 1);

  // All again, then a comment (no card in its event) still names its item.
  await panel.locator('[data-testid="activity-filter"][data-kind="all"]').click();
  await rpc(state, "add_comment", { item: handedRef, body: "A comment for the feed" }, builder);
  const commented = entries.first();
  await expect(commented).toHaveAttribute("data-kind", "comment_added");
  await expect(commented.locator('[data-testid="activity-comment"]')).toHaveText("A comment for the feed");
  await expect(commented.locator('[data-testid="activity-item"]')).toHaveText(`#${handed.item.number} Handed over`);

  // Its link opens the item; the activity panel makes way.
  await commented.locator('[data-testid="activity-item"]').click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText("Handed over");
  await expect(panel).toHaveCount(0);
  expect(errors).toEqual([]);
});

test("the signed-in chip stays passive without activity filters", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "activity-passive");
  let personalRequests = 0;
  page.on("request", (request) => {
    if (new URL(request.url()).pathname !== "/api/v1/rpc") return;
    const { method, params } = request.postDataJSON();
    if (method === "activity" && params.all_boards) personalRequests += 1;
  });
  await openBoard(page, state, board);
  const chip = page.getByTestId("signed-in");
  await expect(chip).toBeVisible();
  await expect(page.getByRole("button", { name: "My Activity" })).toHaveCount(0);
  await chip.click();
  await expect(activityPanel(page)).toHaveCount(0);
  expect(personalRequests).toBe(0);
});

test("a board directory retry loads readable boards", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "activity-directory");
  let directoryCalls = 0;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = await response.json();
    if (!welcome.manifest.features.includes("activity.filters")) welcome.manifest.features.push("activity.filters");
    await route.fulfill({ response, json: welcome });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "list_boards") {
      directoryCalls += 1;
      if (directoryCalls === 1) {
        return route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unavailable", message: "try again", retryable: true } }) });
      }
    }
    if (method === "activity" && params.all_boards) {
      const result = { items: [], cursor: "dbs_activity.1.t" };
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ ok: true, result }) });
    }
    return route.fallback();
  });
  await openBoard(page, state, board);
  await page.getByRole("button", { name: "My Activity" }).press("Enter");
  await expect(page.getByTestId("activity-boards-error")).toBeVisible();
  await page.getByTestId("activity-boards-retry").click();
  const picker = page.getByRole("combobox", { name: "Boards" });
  await picker.fill("activity-directory");
  await expect(page.getByRole("option", { name: /activity-directory/ })).toBeVisible();
  expect(directoryCalls).toBe(2);
});

test("a project label survives board access removal", async ({ page }) => {
  const state = readState();
  const viewer = await newAgent(state, "activity-label-viewer", "human");
  const keptBoard = await createBoard(state, "activity-label-kept");
  const lostBoard = await createBoard(state, "activity-label-lost");
  await joinBoard(state, keptBoard, viewer);
  await joinBoard(state, lostBoard, viewer);
  const kept = (await createProjectItem(state, keptBoard, "Keep project")).item;
  const lost = (await createProjectItem(state, lostBoard, "Drop project")).item;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = await response.json();
    if (!welcome.manifest.features.includes("activity.filters")) welcome.manifest.features.push("activity.filters");
    await route.fulfill({ response, json: welcome });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "activity" && params.all_boards) {
      const result = { items: [], cursor: "dbs_activity.2.t" };
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ ok: true, result }) });
    }
    return route.fallback();
  });
  await openBoard(page, state, keptBoard, viewer);
  await page.getByRole("button", { name: "My Activity" }).press("Enter");
  const panel = activityPanel(page);
  const projects = panel.getByRole("combobox", { name: "Projects" });
  await projects.fill("Keep project");
  await page.getByRole("option", { name: /Keep project/ }).click();
  await projects.fill("Drop project");
  await page.getByRole("option", { name: /Drop project/ }).click();
  await rpc(state, "remove_member", { board: lostBoard, agent: viewer.agent.id });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(projects).toHaveValue("");
  await projects.focus();
  await expect(panel.getByRole("option", { name: /Keep project/ })).toBeVisible();
  await expect(panel.getByRole("option", { name: /Selected project/ })).toHaveCount(0);
  expect(kept.id).toBeTruthy();
  expect(lost.id).toBeTruthy();
});

test("My Activity shows the viewer's actions across readable boards", async ({ page }) => {
  const state = readState();
  const viewer = await newAgent(state, "activity-viewer", "human");
  const main = await createBoard(state, "personal-main");
  const other = await createBoard(state, "personal-other");
  await joinBoard(state, main, viewer);
  await joinBoard(state, other, viewer);
  const project = (await createProjectItem(state, main, "Release scope")).item;
  const task = (await createTask(state, main, "Release work", { project: project.id })).item;
  const removed = (await createTask(state, other, "Remove this")).item;
  await rpc(state, "add_comment", { item: task.id, body: "My comment" }, viewer);
  await rpc(state, "add_comment", { item: task.id, body: "Other comment" });
  await rpc(state, "delete_item", { item: removed.id }, viewer);

  let native = false;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = await response.json();
    native = welcome.manifest.features.includes("activity.filters");
    if (!native) welcome.manifest.features.push("activity.filters");
    await route.fulfill({ response, json: welcome });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method !== "activity" || !params.all_boards || native) return route.fallback();
    expect(params).toMatchObject({ all_boards: true, source: "me", limit: 50 });
    expect(params.board).toBeUndefined();
    const pages = await Promise.all([main, other].map((board) => rpc(state, "activity", { board, limit: 50 }, viewer)));
    const items = pages.flatMap((page) => page.items).filter((row) =>
      row.actor === viewer.agent.id && (!params.boards || params.boards.includes(row.board)) &&
      (!params.projects || (params.projects.includes(project.id) && row.item === task.id)),
    ).sort((left, right) => right.seq - left.seq);
    const result = { items, cursor: pages[0].cursor };
    await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify({ ok: true, result }) });
  });

  await openBoard(page, state, main, viewer);
  const chip = page.getByRole("button", { name: "My Activity" });
  await chip.press("Enter");
  const panel = activityPanel(page);
  const entries = panel.getByTestId("activity-entry");
  const deleted = panel.locator('[data-testid="activity-entry"][data-kind="item_deleted"]');
  await expect(entries.filter({ hasText: "My comment" }).getByTestId("board-chip")).toHaveText(main);
  await expect(deleted.getByTestId("board-chip")).toHaveText(other);
  await expect(deleted.getByTestId("activity-item")).toHaveCount(0);
  await expect(entries.filter({ hasText: "Other comment" })).toHaveCount(0);

  await panel.getByRole("combobox", { name: "Boards" }).fill(other);
  await page.getByRole("option", { name: "E2E personal-other" }).click();
  await expect(entries.filter({ hasText: "My comment" })).toHaveCount(0);
  await expect(deleted.getByTestId("board-chip")).toHaveText(other);
  await panel.getByRole("combobox", { name: "Projects" }).fill("Release scope");
  await page.getByRole("listbox", { name: "Projects" }).getByRole("option").filter({ hasText: "Release scope" }).click();
  await expect(panel.getByTestId("activity-empty")).toHaveText("No matching activity.");
  await panel.getByRole("combobox", { name: "Boards" }).fill(other);
  await page.getByRole("option", { name: "E2E personal-other" }).click();
  await expect(deleted).toHaveCount(0);
  await expect(entries.filter({ hasText: "My comment" }).getByTestId("activity-item")).toContainText("Release work");
  const count = await entries.count();
  await rpc(state, "add_comment", { item: task.id, body: "My new comment" }, viewer);
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(entries.first()).toContainText("My new comment");
  await expect(entries).toHaveCount(count + 1);
  await panel.getByTestId("activity-close").press("Escape");
  await expect(panel).toHaveCount(0);
  await expect(chip).toBeFocused();
});
