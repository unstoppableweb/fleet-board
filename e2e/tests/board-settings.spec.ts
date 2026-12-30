// The board settings page (`#/b/<slug>/settings[/<section>]`): one smoke per
// section group, and the read-only view a non-admin member gets.
import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, frames, getItem, holdBoardStream, joinBoard, newAgent, openBoard, pickItemAction, readState, rpc, waitForDrag, type E2EState } from "../helpers";
import type { Credential } from "../rpc";

const TASK_COLUMNS = ["Backlog", "Queued", "In Progress", "In Review", "Blocked", "Done"];
/** The settings page's writes: a page that unmounted sends none of them. */
const SETTINGS_WRITES = new Set(["update_board", "create_status", "update_status", "reorder_statuses", "delete_status", "create_label", "update_label", "delete_label", "set_member_role", "add_member", "remove_member", "delete_board"]);

async function openSettings(page: Page, state: E2EState, board: string, section = "", as?: Credential): Promise<void> {
  await authorize(page, state, as);
  await page.goto(`${state.httpUrl}/#/b/${encodeURIComponent(board)}/settings${section ? `/${section}` : ""}`);
  await expect(page.locator('[data-testid="board-settings"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
}

const rows = (page: Page) => page.locator('[data-testid="status-row"]');
const row = (page: Page, name: string) => page.locator(`[data-testid="status-row"][data-name="${name}"]`);
const names = (page: Page) => rows(page).evaluateAll((els) => els.map((el) => el.getAttribute("data-name")));
const taskStatuses = async (state: E2EState, board: string): Promise<Array<{ id: string; name: string; category: string; color?: string }>> =>
  (await rpc(state, "get_board", { board })).task_statuses;

test("general: name, description and move policy save; a slug rename is confirmed by typing it, the address follows, and the old slug keeps resolving", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-general");
  const target = await createTask(state, board, "Alias target");
  // The gear in the board header opens the page.
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}`);
  await page.locator('[data-testid="board-settings-open"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  const settings = page.locator('[data-testid="board-settings"]');
  await expect(settings).toHaveAttribute("data-editable", "true");
  await expect(page.locator("main.board")).toBeHidden();

  await page.locator('[data-testid="general-name"]').fill("Release train");
  await page.locator('[data-testid="general-description"]').fill("Ships every Tuesday.");
  await page.locator('[data-testid="general-move-policy"]').selectOption("owner");
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  await expect(page.locator("h1.board-name")).toHaveText("Release train");
  const saved = (await rpc(state, "get_board", { board })).board;
  expect([saved.name, saved.description, saved.move_policy]).toEqual(["Release train", "Ships every Tuesday.", "owner"]);

  // Another client's rename shows in the untouched field (board_updated).
  await rpc(state, "update_board", { board, name: "Release train 2" });
  await expect(page.locator('[data-testid="general-name"]')).toHaveValue("Release train 2");

  // A second live tab, and the view's element, to tell a remount (a new
  // controller, stream and snapshot) from a kept view after the rename.
  const other = await page.context().newPage();
  await other.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(other.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await expect(other.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await page.locator("main.board").evaluate((el) => el.setAttribute("data-kept", "yes"));

  // The slug: a confirmation that says what changes, and the new slug typed.
  const renamed = `${board}-v2`;
  await page.locator('[data-testid="slug-input"]').fill(renamed);
  await page.locator('[data-testid="slug-rename"]').click();
  const dialog = page.locator('[data-testid="confirm"]');
  await expect(dialog).toContainText("Old links and references keep working");
  await expect(dialog).toContainText("no other board can take");
  await expect(dialog.locator('[data-testid="confirm-input"]')).toBeFocused();
  await expect(dialog.locator('[data-testid="confirm-ok"]')).toBeDisabled();
  await dialog.locator('[data-testid="confirm-input"]').fill(board);
  await expect(dialog.locator('[data-testid="confirm-ok"]')).toBeDisabled();
  await dialog.locator('[data-testid="confirm-input"]').fill(renamed);
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(page.locator('[data-testid="general-slug-current"]')).toHaveText(renamed);
  await expect(page).toHaveURL(new RegExp(`#/b/${renamed}/settings$`));
  expect((await rpc(state, "get_board", { board: renamed })).board.name).toBe("Release train 2");
  // The old slug is an alias: it still names the same board.
  const byAlias = (await rpc(state, "get_board", { board })).board;
  expect([byAlias.slug, byAlias.name]).toEqual([renamed, "Release train 2"]);

  // Former slugs: the old slug is listed, in both tabs (released at the end).
  await expect(page.locator(`[data-testid="former-slug"][data-slug="${board}"]`)).toBeVisible();
  await expect(other.locator(`[data-testid="former-slug"][data-slug="${board}"]`)).toBeVisible();

  // The second tab follows the rename live, and its next write (by id) lands.
  await expect(other).toHaveURL(new RegExp(`#/b/${renamed}/settings$`));
  await expect(other.locator('[data-testid="general-slug-current"]')).toHaveText(renamed);
  await other.locator('[data-testid="general-name"]').fill("Release train 3");
  await other.locator('[data-testid="general-save"]').click();
  await expect(other.locator('[data-testid="general-saved"]')).toBeVisible();
  expect((await rpc(state, "get_board", { board: renamed })).board.name).toBe("Release train 3");
  await other.close();

  // Sections have their own addresses; Back returns to the renamed board,
  // and none of it remounts the view.
  await page.locator('[data-testid="settings-nav"][data-section="labels"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${renamed}/settings/labels$`));
  await page.locator('[data-testid="settings-back"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${renamed}$`));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await expect(page.locator("main.board")).toHaveAttribute("data-kept", "yes");

  // An address with the old slug opens the board and is rewritten to the new one.
  const fresh = await page.context().newPage();
  await fresh.goto(`${state.httpUrl}/#/b/${board}/settings/labels`);
  await expect(fresh.locator('[data-testid="board-settings"]')).toHaveAttribute("data-section", "labels", { timeout: 15_000 });
  await expect(fresh).toHaveURL(new RegExp(`#/b/${renamed}/settings/labels$`));
  // So does a unified item link: the same panel as the current slug's, the address rewritten.
  await fresh.goto(`${state.httpUrl}/#/unified/b/${board}/i/${target.item.number}`);
  await fresh.reload();
  await expect(fresh.locator('[data-testid="item-panel"]')).toContainText("Alias target", { timeout: 15_000 });
  await expect(fresh).toHaveURL(new RegExp(`#/unified/b/${renamed}/i/${target.item.number}$`));

  // An admin releases the old slug behind the page's confirmation: it leaves both open lists live
  // (board_updated), and the old slug stops resolving.
  await fresh.goto(`${state.httpUrl}/#/b/${renamed}/settings`);
  await page.goto(`${state.httpUrl}/#/b/${renamed}/settings`);
  const former = page.locator(`[data-testid="former-slug"][data-slug="${board}"]`);
  await expect(fresh.locator(`[data-testid="former-slug"][data-slug="${board}"]`)).toBeVisible({ timeout: 15_000 });
  await former.locator('[data-testid="former-slug-release"]').click();
  const release = page.locator('[data-testid="confirm"]');
  await expect(release).toContainText(`Release ${board}?`);
  await expect(release).toContainText("Links using it stop working, and any board can take the slug.");
  await release.locator('[data-testid="confirm-ok"]').click();
  await expect(former).toHaveCount(0);
  await expect(fresh.locator(`[data-testid="former-slug"][data-slug="${board}"]`)).toHaveCount(0);
  await expect(rpc(state, "get_board", { board })).rejects.toThrow(/not_found/);
  await fresh.close();
});

test("statuses: create, edit with the category warning, reorder by keyboard and pointer, delete with a move; Duplicate is protected", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-status");
  const blocked = await createTask(state, board, "Waiting on vendor", { status: "Blocked" });
  // The first duplicate mark creates the board's Duplicate status.
  await createTask(state, board, "Canonical");
  await createTask(state, board, "Copy");
  await rpc(state, "mark_duplicate", { item: `${board}#3`, of: `${board}#2` });
  await openSettings(page, state, board, "statuses");
  await expect.poll(() => names(page)).toEqual([...TASK_COLUMNS, "Duplicate"]);

  // The Duplicate status: no delete, and its category cannot change.
  const duplicate = page.locator('[data-testid="status-row"][data-role="duplicate"]');
  await expect(duplicate.locator('[data-testid="status-protected"]')).toBeVisible();
  await expect(duplicate.locator('[data-testid="status-delete"]')).toHaveCount(0);
  await duplicate.locator('[data-testid="status-edit"]').click();
  await expect(page.locator('[data-testid="status-edit-category"]')).toBeDisabled();
  await page.locator('[data-testid="status-edit-form"]').getByRole("button", { name: "Cancel" }).click();

  // Create.
  await page.locator('[data-testid="status-new-name"]').fill("QA");
  await page.locator('[data-testid="status-new-category"]').selectOption("review");
  await page.locator('[data-testid="status-new-color-on"]').check();
  await page.locator('[data-testid="status-new-color"]').fill("#ff8800");
  await page.locator('[data-testid="status-create"]').click();
  await expect(row(page, "QA")).toHaveAttribute("data-category", "review");
  expect((await taskStatuses(state, board)).find((s) => s.name === "QA")).toMatchObject({ category: "review", color: "#ff8800" });

  // Rename and recategorise: the warning names what agents see change.
  await row(page, "QA").locator('[data-testid="status-edit"]').click();
  await page.locator('[data-testid="status-edit-name"]').fill("Quality");
  await page.locator('[data-testid="status-edit-category"]').selectOption("active");
  await expect(page.locator('[data-testid="status-category-warning"]')).toContainText("task next");
  // The save's status_updated reloads the board, and the page reads the sets
  // again: wait for that re-read so it cannot land mid-sequence.
  const reread = page.waitForResponse((response) => response.url().endsWith("/api/v1/rpc") && (response.request().postData() ?? "").includes('"get_board"'));
  await page.locator('[data-testid="status-save"]').click();
  await expect(row(page, "Quality")).toHaveAttribute("data-category", "active");
  await expect(page.locator('[data-testid="status-edit-form"]')).toHaveCount(0);
  await expect.poll(async () => (await taskStatuses(state, board)).find((s) => s.name === "Quality")?.category).toBe("active");
  await reread;

  // Keyboard reorder: Shift+Space lifts, arrows move, Space drops.
  await waitForDrag(row(page, "Quality"));
  await row(page, "Quality").focus();
  await expect(row(page, "Quality")).toBeFocused();
  await page.keyboard.press("Shift+Space");
  await expect(row(page, "Quality")).toHaveClass(/lifted/);
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("Space");
  const keyboardOrder = ["Backlog", "Queued", "In Progress", "In Review", "Blocked", "Quality", "Done", "Duplicate"];
  await expect.poll(() => names(page)).toEqual(keyboardOrder);
  await expect.poll(async () => (await taskStatuses(state, board)).map((s) => s.name)).toEqual(keyboardOrder);

  // Pointer reorder: Backlog dragged below Queued. A drag can't start while
  // the keyboard reorder is still pending on the page (its answer can land
  // after the daemon already shows the order): wait for it to settle.
  await expect(page.locator('[data-testid="status-list"]')).not.toHaveAttribute("aria-busy", "true");
  // Measure until both boxes come from attached rows.
  type Box = { x: number; y: number; width: number; height: number };
  const boxes: { from: Box | null; to: Box | null } = { from: null, to: null };
  await expect
    .poll(async () => {
      boxes.from = await row(page, "Backlog").boundingBox();
      boxes.to = await row(page, "Queued").boundingBox();
      return boxes.from !== null && boxes.to !== null;
    })
    .toBe(true);
  const { from, to } = boxes;
  if (!from || !to) throw new Error("Could not measure the status rows.");
  await waitForDrag(row(page, "Backlog"));
  await page.mouse.move(from.x + 40, from.y + from.height / 2);
  await page.mouse.down();
  for (let step = 1; step <= 8; step += 1) await page.mouse.move(from.x + 40, from.y + from.height / 2 + ((to.y + to.height - from.y) * step) / 8);
  await page.mouse.up();
  const pointerOrder = ["Queued", "Backlog", "In Progress", "In Review", "Blocked", "Quality", "Done", "Duplicate"];
  await expect.poll(() => names(page)).toEqual(pointerOrder);
  await expect.poll(async () => (await taskStatuses(state, board)).map((s) => s.name)).toEqual(pointerOrder);

  // Another client's rename arrives live.
  await rpc(state, "update_status", { board, kind: "task", status: "In Review", name: "Review" });
  await expect(row(page, "Review")).toBeVisible();

  // Delete with a required destination for its items (never the Duplicate status).
  await row(page, "Blocked").locator('[data-testid="status-delete"]').click();
  const dialog = page.locator('[data-testid="confirm"]');
  await expect(dialog.locator('[data-testid="confirm-ok"]')).toBeDisabled();
  await expect(dialog.locator('[data-testid="status-move-to"] option', { hasText: "Duplicate" })).toHaveCount(0);
  await dialog.locator('[data-testid="status-move-to"]').selectOption({ label: "Backlog" });
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(row(page, "Blocked")).toHaveCount(0);
  const moved = (await getItem(state, `${board}#${blocked.item.number}`)).item;
  expect((await taskStatuses(state, board)).find((s) => s.id === moved.status_id)?.name).toBe("Backlog");

  // The cap of 32 ordinary statuses: the daemon's refusal shows.
  const ordinary = (await taskStatuses(state, board)).filter((s) => s.name !== "Duplicate").length;
  for (let n = ordinary; n < 32; n += 1) await rpc(state, "create_status", { board, kind: "task", name: `Extra ${n}`, category: "active" });
  await page.locator('[data-testid="status-new-name"]').fill("One too many");
  await page.locator('[data-testid="status-create"]').click();
  await expect(page.locator('[data-testid="statuses-error"]')).toContainText("32");

  // Changing status sets with a draft requires confirmation.
  await page.locator('[data-testid="status-tab"][data-kind="task"]').press("ArrowRight");
  await page.getByRole("dialog", { name: "Discard unsaved changes?" }).getByRole("button", { name: "Discard changes" }).click();
  const projectTab = page.locator('[data-testid="status-tab"][data-kind="project"]');
  await expect(projectTab).toBeFocused();
  await expect(projectTab).toHaveAttribute("aria-selected", "true");
  await expect(page.getByTestId("status-new-name")).toHaveValue("");
  const projectNames = (await rpc(state, "get_board", { board })).project_statuses.map((s: { name: string }) => s.name);
  await expect.poll(() => names(page)).toEqual(projectNames);
});

test("labels: create in a group with applies-to and a custom color, rename and ungroup, delete with the warning", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-labels");
  await openSettings(page, state, board, "labels");
  const label = (name: string) => page.locator(`[data-testid="label-row"][data-name="${name}"]`);

  await page.locator('[data-testid="label-new-name"]').fill("Priority");
  await page.locator('[data-testid="label-create"]').click();
  await expect(label("Priority")).toBeVisible();
  await page.locator('[data-testid="label-new-name"]').fill("P1");
  await page.locator('[data-testid="label-new-group"]').selectOption({ label: "Priority" });
  await page.locator('[data-testid="label-new-applies"]').selectOption("task");
  const color = page.getByLabel("Color swatch", { exact: true });
  await expect(color).toBeDisabled();
  await page.getByRole("checkbox", { name: "Custom color", exact: true }).check();
  await color.fill("#d64545");
  await page.locator('[data-testid="label-create"]').click();
  await expect(label("P1")).toHaveAttribute("data-group", "Priority");
  await expect(label("P1")).toHaveAttribute("data-applies", "task");
  await expect(label("P1")).toContainText("Priority › P1");
  const listed = (await rpc(state, "list_labels", { board })).items.find((l: { name: string }) => l.name === "P1");
  expect(listed).toMatchObject({ applies_to: "task", color: "#d64545" });

  // Rename and leave the group.
  await label("P1").locator('[data-testid="label-edit"]').click();
  await page.locator('[data-testid="label-edit-name"]').fill("Urgent");
  await page.locator('[data-testid="label-edit-group"]').selectOption("");
  await page.locator('[data-testid="label-save"]').click();
  await expect(label("Urgent")).toBeVisible();
  await expect(label("Urgent")).not.toHaveAttribute("data-group", /.+/);

  // Delete: it leaves every item that carried it.
  const task = await createTask(state, board, "Hot fix", { labels: ["Urgent"] });
  await label("Urgent").locator('[data-testid="label-delete"]').click();
  const dialog = page.locator('[data-testid="confirm"]');
  await expect(dialog).toContainText("removed from every task and project");
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(label("Urgent")).toHaveCount(0);
  expect((await getItem(state, `${board}#${task.item.number}`)).item.labels ?? []).toEqual([]);
});

test("members: a role change applies, another admin's arrives live, the last admin's demotion and removal are refused, and an agent is added and removed", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-members");
  const other = await newAgent(state, "set-member");
  await joinBoard(state, board, other);
  // Registered before the page opens: the add picker reads the agents once.
  const newcomer = await newAgent(state, "set-newcomer");
  await openSettings(page, state, board, "members");
  const member = (name: string) => page.locator(`[data-testid="settings-member"][data-name="${name}"]`);
  await expect(member(other.agent.name)).toHaveAttribute("data-role", "member");
  await expect(member(state.agent.name)).toHaveAttribute("data-role", "admin");

  await member(other.agent.name).locator('[data-testid="member-role-select"]').selectOption("admin");
  await expect(member(other.agent.name)).toHaveAttribute("data-role", "admin");
  const role = async (name: string): Promise<string> =>
    (await rpc(state, "list_members", { board })).items.find((m: { agent: { name: string } }) => m.agent.name === name).role;
  expect(await role(other.agent.name)).toBe("admin");

  // Another client demotes them again: member_role_changed patches the row.
  await rpc(state, "set_member_role", { board, agent: other.agent.name, role: "member" });
  await expect(member(other.agent.name)).toHaveAttribute("data-role", "member");

  // Demoting yourself asks first; Cancel puts the picker back and sends nothing.
  const own = member(state.agent.name).locator('[data-testid="member-role-select"]');
  const dialog = page.locator('[data-testid="confirm"]');
  await own.selectOption("member");
  await expect(dialog).toContainText("You will lose admin rights on this board");
  await dialog.locator('[data-testid="confirm-cancel"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(own).toHaveValue("admin");
  // Confirmed, the only admin still cannot step down: the daemon's message, the role unchanged.
  await own.selectOption("member");
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(page.locator('[data-testid="settings-members-error"]')).toContainText("last admin");
  await expect(own).toHaveValue("admin");
  expect(await role(state.agent.name)).toBe("admin");

  // Add an agent through the picker: a member by default.
  const members = async (): Promise<string[]> => (await rpc(state, "list_members", { board })).items.map((m: { agent: { name: string } }) => m.agent.name);
  const addPicker = page.getByTestId("member-add-agent");
  const addMenu = page.getByRole("menu", { name: "Agent to add" });
  const newcomerOption = addMenu.locator(`[data-testid="member-add-option"][data-agent="${newcomer.agent.id}"]`);
  await addPicker.click();
  await newcomerOption.click();
  await page.locator('[data-testid="member-add"]').click();
  await expect(member(newcomer.agent.name)).toHaveAttribute("data-role", "member");
  expect(await role(newcomer.agent.name)).toBe("member");
  await addPicker.click();
  await expect(addMenu).toBeVisible();
  await expect(newcomerOption).toHaveCount(0);
  await page.keyboard.press("Escape");

  // Remove them, behind a confirmation that says their claims stay.
  await member(newcomer.agent.name).locator('[data-testid="member-remove"]').click();
  await expect(dialog).toContainText("claims");
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(member(newcomer.agent.name)).toHaveCount(0);
  expect(await members()).not.toContain(newcomer.agent.name);

  // Removing yourself is worded as leaving; the last admin cannot: the daemon's message, the row kept.
  await member(state.agent.name).locator('[data-testid="member-remove"]').click();
  await expect(dialog.locator("h2")).toHaveText("Leave this board?");
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(dialog.locator('[data-testid="confirm-error"]')).toContainText("last admin");
  await dialog.locator('[data-testid="confirm-cancel"]').click();
  await expect(member(state.agent.name)).toBeVisible();

  // Another admin's add arrives live (member_joined), with its role.
  await rpc(state, "add_member", { board, agent: newcomer.agent.name, role: "admin" });
  await expect(member(newcomer.agent.name)).toHaveAttribute("data-role", "admin");
});

test("a successful hosted self-removal reloads after a board stream reset", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-self-removal");
  const viewer = await newAgent(state, "set-viewer", "human");
  await rpc(state, "add_member", { board, agent: viewer.agent.id, role: "admin" });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  const stream = await holdBoardStream(page);
  await page.route(/\/api\/v1\/inbox\/events(?:\?|$)/, () => page.waitForEvent("close"));
  const held = Promise.withResolvers<void>();
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "inbox_after") return route.fulfill({ json: { ok: true, result: { events: [], cursor: params.after } } });
    if (method !== "remove_member") return route.fallback();
    await held.promise;
    await route.continue();
  });
  await authorize(page, state, viewer);
  const settingsUrl = `${boardUrl(state, board)}/settings`;
  await page.goto(settingsUrl);
  await page.locator('[data-testid="settings-nav"][data-section="members"]').click();
  const self = page.locator(`[data-testid="settings-member"][data-name="${viewer.agent.name}"]`);
  const confirm = page.getByTestId("confirm");
  const call = (method: string) => (request: import("@playwright/test").Request) =>
    request.url().endsWith("/api/v1/rpc") && request.postDataJSON()?.method === method;
  try {
    await self.getByTestId("member-remove").click();
    const sending = page.waitForRequest(call("remove_member"));
    await confirm.getByTestId("confirm-ok").click();
    const request = await sending;
    const refreshed = page.waitForResponse((response) => call("get_board_view")(response.request()) && response.ok());
    stream.end();
    await refreshed;
    await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live");
    await expect(self).toBeVisible();
    const navigation = page.waitForRequest((request) => request.isNavigationRequest() && request.frame() === page.mainFrame(), { timeout: 7000 });
    held.resolve();
    expect((await request.response())?.ok()).toBe(true);
    await navigation;
    const notice = page.getByText("A board is no longer available to you. Reload the page to continue.", { exact: true });
    await expect(notice).toBeVisible();
    await expect(self).toHaveCount(0);
    await page.goBack();
    await expect(page).toHaveURL(settingsUrl);
    await expect(notice).toBeVisible();
    await page.goForward();
    await expect(page).toHaveURL(`${settingsUrl}/members`);
    await expect(notice).toBeVisible();
  } finally {
    held.resolve();
    await rpc(state, "delete_board", { board });
  }
});

test("danger zone: deleting the board needs its slug typed, then goes to the board picker", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-delete");
  await openSettings(page, state, board);
  await page.locator('[data-testid="board-delete"]').click();
  const dialog = page.locator('[data-testid="confirm"]');
  await expect(dialog).toHaveAttribute("role", "dialog");
  await expect(dialog.locator('[data-testid="confirm-ok"]')).toBeDisabled();
  // Escape cancels, focus goes back to the button, and nothing is deleted.
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(page.locator('[data-testid="board-delete"]')).toBeFocused();
  expect((await rpc(state, "get_board", { board })).board.slug).toBe(board);

  // A second tab has settings open with an unsaved draft when the board goes.
  const other = await page.context().newPage();
  await other.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(other.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await expect(other.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await other.locator('[data-testid="general-name"]').fill("Unsaved draft");
  const writes: string[] = [];
  other.on("request", (request) => {
    const method = /"method":"([a-z_]+)"/.exec(request.postData() ?? "")?.[1];
    if (request.url().endsWith("/api/v1/rpc") && method !== undefined && SETTINGS_WRITES.has(method)) writes.push(method);
  });

  await page.locator('[data-testid="board-delete"]').click();
  await dialog.locator('[data-testid="confirm-input"]').fill(board);
  await dialog.locator('[data-testid="confirm-ok"]').click();
  await expect(page.locator("main.picker")).toBeVisible();
  await expect(page).toHaveURL(/#\/$/);
  await expect(rpc(state, "get_board", { board })).rejects.toThrow(/not_found/);

  // The other tab's page unmounts (no dialog, no write), and says the board is gone.
  await expect(other.locator('[data-testid="board-deleted"]')).toBeVisible();
  await expect(other.locator('[data-testid="board-settings"]')).toHaveCount(0);
  await expect(other.locator('[data-testid="confirm"]')).toHaveCount(0);
  await other.locator('[data-testid="board-deleted"] a').click();
  await expect(other.locator("main.picker")).toBeVisible();
  expect(writes).toEqual([]);
  await other.close();
});

test("a member who is not an admin sees the settings read-only, and a promotion makes them editable live", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-readonly");
  await rpc(state, "create_label", { board, name: "bug" });
  const viewer = await newAgent(state, "set-viewer", "human");
  await joinBoard(state, board, viewer);
  await openSettings(page, state, board, "", viewer);
  const settings = page.locator('[data-testid="board-settings"]');
  await expect(settings).toHaveAttribute("data-editable", "false");
  await expect(page.locator('[data-testid="settings-readonly"]')).toHaveText("Only board admins can change settings.");
  const appearanceLink = page.getByRole("link", { name: "Change board icon and color" });
  await expect(appearanceLink).toHaveCount(0);
  await expect(page.locator('[data-testid="general-name"]')).toBeDisabled();
  await expect(page.locator('[data-testid="general-save"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="slug-input"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="board-delete"]')).toHaveCount(0);

  await page.locator('[data-testid="settings-nav"][data-section="statuses"]').click();
  await expect(rows(page)).toHaveCount(TASK_COLUMNS.length);
  await expect(page.locator('[data-testid="status-edit"], [data-testid="status-delete"], [data-testid="status-create-form"]')).toHaveCount(0);
  await expect(rows(page).first()).not.toHaveAttribute("tabindex", /.*/);

  await page.locator('[data-testid="settings-nav"][data-section="labels"]').click();
  await expect(page.locator('[data-testid="label-row"]')).toHaveCount(1);
  await expect(page.locator('[data-testid="label-edit"], [data-testid="label-delete"], [data-testid="label-create-form"]')).toHaveCount(0);

  await page.locator('[data-testid="settings-nav"][data-section="members"]').click();
  await expect(page.locator('[data-testid="member-role"]')).toHaveCount(2);
  await expect(page.locator('[data-testid="member-role-select"]')).toHaveCount(0);

  await page.locator('[data-testid="settings-nav"][data-section="instructions"]').click();
  await expect(page.locator('[data-testid="settings-instructions-edit"]')).toHaveCount(0);

  // Promoted by an admin: the page turns editable without a reload.
  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "admin" });
  await expect(settings).toHaveAttribute("data-editable", "true");
  await expect(page.locator('[data-testid="settings-instructions-edit"]')).toBeVisible();
  await appearanceLink.press("Enter");
  await expect(settings).toHaveAttribute("data-section", "general");
  const picker = page.getByRole("dialog", { name: "Board icon and color" });
  await expect(picker.getByRole("searchbox")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(appearanceTrigger(page)).toBeFocused();
});

// An unknown role never leaves the page
// editable. A failed membership read says so with Retry (the board view and
// the settings page); once the role is known the admin edits. A stream reset
// keeps that role while it is read again, but a failed re-read leaves it
// unconfirmed: read-only with Retry again (PR #72 review run 3). A write
// refused with `admin_required` (a demotion the stream has not delivered
// yet, stubbed here) turns the page read-only.
test("an unknown role is read-only with Retry, a reset's failed role re-read too, and a write refused as not an admin turns the page read-only", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-role-gate");
  let failMembers = true;
  let refuseUpdate = false;
  let snapshots = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postData() ?? "";
    if (body.includes('"get_board_view"')) {
      snapshots += 1;
      if (failMembers) {
        const response = await route.fetch();
        const json = await response.json();
        if (json?.result) delete json.result.viewer_role;
        await route.fulfill({ response, json });
        return;
      }
    }
    if (failMembers && body.includes('"list_members"')) {
      await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unavailable", message: "busy", retryable: true } }) });
    } else if (refuseUpdate && body.includes('"update_board"')) {
      await route.fulfill({
        status: 403,
        contentType: "application/json",
        body: JSON.stringify({ ok: false, error: { code: "forbidden", message: "only a board admin can do that", details: { reason: "admin_required", board }, retryable: false } }),
      });
    } else await route.fallback();
  });
  // The stream is held and short reads are blocked until end().
  const stream = await holdBoardStream(page);
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}`);
  await expect(page.locator('[data-testid="membership-error"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator("main.board")).toHaveAttribute("data-admin", "unknown");

  await page.locator('[data-testid="board-settings-open"]').click();
  const settings = page.locator('[data-testid="board-settings"]');
  await expect(settings).toHaveAttribute("data-access", "failed");
  await expect(settings).toHaveAttribute("data-editable", "false");
  await expect(page.locator('[data-testid="settings-role-error"]')).toBeVisible();
  await expect(page.locator('[data-testid="membership-error"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="general-name"]')).toBeDisabled();
  await expect(appearanceTrigger(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="general-save"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="slug-input"]')).toHaveCount(0);

  failMembers = false;
  await page.locator('[data-testid="settings-role-retry"]').click();
  await expect(settings).toHaveAttribute("data-access", "edit");
  await expect(page.locator('[data-testid="settings-role-error"]')).toHaveCount(0);

  // A stream reset whose role re-read fails: the admin role it carried is
  // unconfirmed, so nothing can be saved (Retry offered), but that is not a
  // loss of access: an open editor and its draft stay, and leaving still asks
  // (PR #72 review run 4).
  await page.locator('[data-testid="settings-nav"][data-section="instructions"]').click();
  await page.locator('[data-testid="settings-instructions-edit"]').click();
  const editor = page.locator('[data-testid="instructions-editor"]');
  const draft = "Kept through a failed role re-read.";
  await editor.fill(draft);
  failMembers = true;
  const before = snapshots;
  stream.end();
  await expect.poll(() => snapshots).toBe(before + 1);
  await expect(settings).toHaveAttribute("data-access", "failed");
  await expect(settings).toHaveAttribute("data-editable", "false");
  await expect(page.locator('[data-testid="settings-role-error"]')).toBeVisible();
  await expect(editor).toHaveValue(draft);
  await expect(page.locator('[data-testid="instructions-save"]')).toBeDisabled();
  await page.locator('[data-testid="settings-nav"][data-section="general"]').click();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("Instructions");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(page).toHaveURL(/settings\/instructions$/);
  await expect(editor).toHaveValue(draft);
  failMembers = false;
  await page.locator('[data-testid="settings-role-retry"]').click();
  await expect(settings).toHaveAttribute("data-access", "edit");
  await expect(page.locator('[data-testid="settings-role-error"]')).toHaveCount(0);
  // Retry restores saving, and the draft is still the one typed.
  await expect(editor).toHaveValue(draft);
  await page.locator('[data-testid="instructions-save"]').click();
  await expect(editor).toHaveCount(0);
  expect((await rpc(state, "get_board", { board })).board.instructions).toBe(draft);
  await page.locator('[data-testid="settings-nav"][data-section="general"]').click();
  await expect(page.locator('[data-testid="confirm"]')).toHaveCount(0);

  refuseUpdate = true;
  await page.locator('[data-testid="general-name"]').fill("Never saved");
  await page.locator('[data-testid="general-save"]').click();
  await expect(settings).toHaveAttribute("data-access", "read-only");
  await expect(page.locator('[data-testid="settings-readonly"]')).toHaveText("Only board admins can change settings.");
  await expect(page.locator('[data-testid="general-save"]')).toHaveCount(0);
  expect((await rpc(state, "get_board", { board })).board.name).not.toBe("Never saved");
});

// `hashchange` fires after the browser has moved, so a
// refused Back or Forward must undo the move, not overwrite the entry it
// moved to. Keep editing, then save: the history is the one before.
test("a refused Back or Forward keeps the history: after Keep editing and a save, Back and Forward go where they would have", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-history");
  await openBoard(page, state, board);
  await page.locator('[data-testid="board-settings-open"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  const settings = page.locator('[data-testid="board-settings"]');
  await expect(settings).toHaveAttribute("data-access", "edit");
  const name = page.locator('[data-testid="general-name"]');
  const confirm = page.locator('[data-testid="confirm"]');

  // Back refused: still on settings, the draft kept.
  await name.fill("Kept through Back");
  await page.goBack();
  await expect(confirm).toBeVisible();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("General");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(confirm).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await expect(name).toHaveValue("Kept through Back");
  // Saved: Back now goes to the board view it came from.
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
  await expect(settings).toHaveCount(0);
  await expect(page.locator("main.board")).toBeVisible();

  // Forward refused the same way: settings (General), then Instructions, Back to General with a draft.
  await page.goForward();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await page.locator('[data-testid="settings-nav"][data-section="instructions"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings/instructions$`));
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await name.fill("Kept through Forward");
  await page.goForward();
  await expect(confirm).toBeVisible();
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await expect(name).toHaveValue("Kept through Forward");
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  await page.goForward();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings/instructions$`));
  await expect(settings).toHaveAttribute("data-section", "instructions");
  // And Back twice from there: General, then the board view.
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
});

async function openEmptyBoardPicker(page: Page, state: E2EState): Promise<void> {
  const viewer = await newAgent(state, "empty-picker", "human");
  // The shared daemon has seed boards. Give this page an empty list.
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string } | null;
    if (body?.method === "list_boards") {
      const response = await route.fetch();
      const json = await response.json();
      if (json.ok) json.result = { ...json.result, items: [], next: null };
      await route.fulfill({ response, json });
    } else {
      await route.continue();
    }
  });
  await authorize(page, state, viewer);
  await page.goto(`${state.httpUrl}/#/`);
}

test("local board picker and navigation show an empty board list", async ({ page }) => {
  const state = readState();
  await openEmptyBoardPicker(page, state);

  await expect(page.getByRole("main")).toHaveText("No boards yet. Create one with board board create <slug>.");
  const boards = page.locator("#nav-boards");
  await expect(boards).toHaveText("No boards yet. Board list");
  await expect(boards.getByRole("link", { name: "Board list" })).toBeVisible();
});

test("hosted board picker and navigation show an empty board list", async ({ page }) => {
  const state = readState();
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as { manifest: { features: string[] } };
    welcome.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json: welcome });
  });
  await openEmptyBoardPicker(page, state);

  await expect(page.getByRole("main")).toHaveText("You don’t have access to any boards. Ask a board administrator for access.");
  const boards = page.locator("#nav-boards");
  await expect(boards).toHaveText("No readable boards. Board list");
  await expect(boards.getByRole("link", { name: "Board list" })).toBeVisible();
});

test("manifest gaps: hides delete_board, find-pr, and waiting controls on picker, board, and settings", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-manifest-gaps");
  const findItemCalls: string[] = [];
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as {
      manifest: { methods: string[]; features: string[] };
    };
    welcome.manifest.methods = welcome.manifest.methods.filter(
      (m) => m !== "delete_board" && m !== "find_items",
    );
    welcome.manifest.features = welcome.manifest.features.filter(
      (f) => f !== "item.title_search",
    );
    await route.fulfill({ json: welcome });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string } | null;
    if (body?.method === "find_items") findItemCalls.push(body.method);
    await route.continue();
  });
  await openBoard(page, state, board);
  await expect(page.locator('[data-testid="find-pr-toggle"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="waiting-toggle"]')).toHaveCount(0);
  await page.goto(`${state.httpUrl}/#/`);
  await expect(page.locator('[data-testid="unified-entry"]')).toBeVisible();
  await expect(page.locator('[data-testid="find-pr-toggle"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="waiting-toggle"]')).toHaveCount(0);
  await openSettings(page, state, board);
  await expect(page.locator('[data-testid="settings-danger"]')).toHaveCount(0);
  expect(findItemCalls).toEqual([]);
});

test("manifest gaps: item.title_search without find_items turns title search off in the item panel and sends no find_items", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "set-title-gap");
  await createTask(state, board, "Alpha task");
  const created = await createTask(state, board, "Beta task");
  const findItemCalls: string[] = [];
  let featureKept = false;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as { manifest: { methods: string[]; features: string[] } };
    // Only the method goes: the feature stays advertised.
    welcome.manifest.methods = welcome.manifest.methods.filter((m) => m !== "find_items");
    featureKept = welcome.manifest.features.includes("item.title_search");
    await route.fulfill({ json: welcome });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string } | null;
    if (body?.method === "find_items") findItemCalls.push(body.method);
    await route.continue();
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  expect(featureKept).toBe(true);

  // The dependency picker takes typed references only: no title hint, no search, "#1" still adds.
  await pickItemAction(page, "action-deps");
  const field = panel.locator('[data-testid="dep-input"]');
  await expect(field).not.toHaveAttribute("placeholder", /Search by title/);
  await field.click();
  await field.pressSequentially("Alpha");
  await expect(page.getByText("Type a task number, like #12.")).toBeVisible();
  await expect(page.locator('[role="listbox"] [role="option"]')).toHaveCount(0);
  await field.fill("#1");
  await panel.locator('[data-testid="dep-add"]').click();
  await expect(panel.locator('[data-testid="dep-entry"][data-ref="#1"]')).toBeVisible();

  // The parent menu says so, lists no matches and sends no search.
  await pickItemAction(page, "action-parent");
  const menu = page.getByTestId("parent-menu");
  await expect(menu).toBeVisible();
  await page.keyboard.type("Alpha");
  await expect(menu).toContainText("Title search is not supported by this store.");
  await expect(page.getByTestId("parent-option")).toHaveCount(0);
  // First Escape clears the filter query; second Escape closes the menu.
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  expect(findItemCalls).toEqual([]);
});

const appearanceTrigger = (page: Page) => page.getByRole("button", { name: "Change icon and color", exact: true });
const appearancePicker = (page: Page) => page.getByRole("dialog", { name: "Board icon and color" });

const appearanceTest = test.extend<{ appearanceBoard: string }>({
  appearanceBoard: async ({}, use) => {
    const state = readState();
    const board = await createBoard(state, "picker");
    try {
      await use(board);
    } finally {
      await rpc(state, "update_board", { board, icon: null, color: null });
    }
  },
});

appearanceTest("appearance: hosted access loss reloads and discards the General draft", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  const viewer = await newAgent(state, "picker-viewer", "human");
  await joinBoard(state, board, viewer);
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  let writes = 0;
  await page.route("**/api/v1/rpc", (route) => {
    if (route.request().postDataJSON()?.method === "update_board") writes += 1;
    return route.fallback();
  });
  await openSettings(page, state, board, "", viewer);
  const settings = page.getByTestId("board-settings");
  const trigger = appearanceTrigger(page);
  const picker = appearancePicker(page);
  await expect(settings).toHaveAttribute("data-access", "read-only");
  await expect(trigger).toHaveCount(0);

  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "admin" });
  await trigger.click();
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await expect(page.getByTestId("general-save")).toBeEnabled();
  await picker.getByRole("button", { name: "Red", exact: true }).click();

  const reload = page.waitForRequest((request) => request.isNavigationRequest() &&
    request.frame() === page.mainFrame());
  await rpc(state, "remove_member", { board, agent: viewer.agent.id });
  await reload;
  await expect(page.getByRole("alert")).toHaveText("A board is no longer available to you. Reload the page to continue.");
  await expect(picker).toHaveCount(0);
  await expect(trigger).toHaveCount(0);
  expect(await page.evaluate(() => (performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming).type)).toBe("reload");
  expect(writes).toBe(0);
});

appearanceTest("appearance: recovery keeps the picker and waits for the role", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  let recover = false;
  let failRole = true;
  let releaseSnapshot!: () => void;
  const snapshot = new Promise<void>((resolve) => { releaseSnapshot = resolve; });
  let releaseRole!: () => void;
  const role = new Promise<void>((resolve) => { releaseRole = resolve; });
  let writes = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const method = route.request().postDataJSON()?.method;
    if (recover && method === "get_board_view") {
      await snapshot;
      const response = await route.fetch();
      const json = await response.json();
      delete json.result.viewer_role;
      return route.fulfill({ response, json });
    }
    if (recover && method === "list_members") {
      await role;
      if (failRole) return route.fulfill({
        status: 503,
        json: { ok: false, error: { code: "unavailable", message: "busy", retryable: true } },
      });
    }
    if (method === "update_board") writes++;
    return route.fallback();
  });
  try {
    await openSettings(page, state, board);
    const picker = appearancePicker(page);
    const trigger = appearanceTrigger(page);
    const save = page.getByTestId("general-save");
    await trigger.click();
    await picker.getByRole("button", { name: "Folder", exact: true }).click();
    await picker.getByRole("searchbox").fill("fold");
    await picker.getByRole("button", { name: "Custom color" }).click();
    const hex = picker.getByRole("textbox", { name: "Hex" });
    await hex.fill("#AbC");
    await hex.press("Enter");
    const choice = picker.getByRole("button", { name: "Folder", exact: true });
    recover = true;
    const reloading = page.waitForRequest((request) => request.postDataJSON()?.method === "get_board_view");
    await rpc(state, "create_status", { board, kind: "task", name: "Reloaded", category: "active" });
    await reloading;
    await expect(hex).toHaveValue("#AbC");
    await expect(hex).toBeFocused();
    await expect(picker.getByRole("searchbox")).toHaveValue("fold");
    await expect(choice).toBeDisabled();
    await expect(save).toBeDisabled();
    const checking = page.waitForRequest((request) => request.postDataJSON()?.method === "list_members");
    releaseSnapshot();
    await checking;
    await expect(choice).toBeDisabled();
    await expect(save).toBeDisabled();
    await save.evaluate((el) => (el as HTMLButtonElement).form!.requestSubmit());
    expect(writes).toBe(0);
    releaseRole();
    await expect(page.getByTestId("settings-role-error")).toBeVisible();
    await expect(choice).toBeDisabled();
    await expect(hex).toHaveValue("#AbC");
    failRole = false;
    await page.getByTestId("settings-role-retry").click();
    await expect(picker).toHaveCount(0);
    await expect(save).toBeEnabled();
    await save.click();
    await expect(page.getByTestId("general-saved")).toBeVisible();
    expect((await rpc(state, "get_board", { board })).board).toMatchObject({ icon: "folder", color: "#aabbcc" });
  } finally {
    releaseSnapshot();
    releaseRole();
  }
});

appearanceTest("appearance: a role change during the feature check prevents the write", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  const viewer = await newAgent(state, "picker-admin", "human");
  await joinBoard(state, board, viewer);
  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "admin" });
  await openSettings(page, state, board, "", viewer);
  await appearanceTrigger(page).click();
  await appearancePicker(page).getByRole("button", { name: "Folder", exact: true }).click();

  let writes = 0;
  await page.route("**/api/v1/rpc", (route) => {
    if (route.request().postDataJSON()?.method === "update_board") writes += 1;
    return route.fallback();
  });
  let releaseCheck!: () => void;
  const waiting = new Promise<void>((resolve) => { releaseCheck = resolve; });
  await page.route("**/api/v1/hello", async (route) => {
    await waiting;
    await route.fallback();
  }, { times: 1 });
  const check = page.waitForRequest("**/api/v1/hello");
  await page.getByTestId("general-save").click();
  await check;
  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "member" });
  await expect(page.getByTestId("board-settings")).toHaveAttribute("data-access", "read-only");
  const checked = page.waitForResponse("**/api/v1/hello");
  releaseCheck();
  await checked;
  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "admin" });
  await expect(page.getByTestId("general-save")).toBeDisabled();
  expect(writes).toBe(0);
});

appearanceTest("appearance: discarding General during the feature check never sends the draft", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  // Hold the Instructions navigation before App can unmount General.
  await page.addInitScript((destination) => {
    const instructionsHeld = new Promise<void>((resolve) => {
      window.addEventListener("hashchange", function hold(event) {
        if (new URL(event.newURL).hash !== destination) return;
        window.removeEventListener("hashchange", hold, true);
        event.stopImmediatePropagation();
        resolve();
      }, true);
    });
    Object.assign(window, { instructionsHeld });
  }, `#/b/${encodeURIComponent(board)}/settings/instructions`);
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  await appearancePicker(page).getByRole("button", { name: "Folder", exact: true }).click();
  await page.getByTestId("general-name").fill("Discard this name");

  let writes = 0;
  await page.route("**/api/v1/rpc", (route) => {
    if (route.request().postDataJSON()?.method === "update_board") writes += 1;
    return route.fallback();
  });
  let releaseCheck!: () => void;
  const waiting = new Promise<void>((resolve) => { releaseCheck = resolve; });
  await page.route("**/api/v1/hello", async (route) => {
    await waiting;
    await route.fallback();
  }, { times: 1 });
  const check = page.waitForRequest("**/api/v1/hello");
  try {
    const save = page.getByTestId("general-save");
    await save.click();
    await check;
    await page.locator('[data-testid="settings-nav"][data-section="instructions"]').click();
    await page.getByRole("button", { name: "Discard changes" }).click();
    await page.evaluate(() => (window as unknown as { instructionsHeld: Promise<void> }).instructionsHeld);
    await expect(page).toHaveURL(/\/settings\/instructions$/);
    await expect(page.getByTestId("settings-general")).toBeVisible();
    const checked = page.waitForResponse("**/api/v1/hello");
    releaseCheck();
    await (await checked).finished();
    await expect(save).toBeEnabled();
    expect(writes).toBe(0);
    const saved = (await rpc(state, "get_board", { board })).board;
    expect(saved.icon).toBeUndefined();
    expect(saved.name).not.toBe("Discard this name");
  } finally {
    releaseCheck();
  }
});

appearanceTest("appearance: a General pick after Discard asks again before a queued Back", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openBoard(page, state, board);
  await page.getByTestId("board-settings-open").click();
  const picker = appearancePicker(page);
  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await page.evaluate(() => {
    const go = history.go.bind(history);
    let held: number | undefined;
    history.go = (delta) => {
      held = delta;
      history.go = go;
    };
    Object.assign(window, { finishUndo: () => go(held) });
  });
  await page.evaluate(() => history.back());
  const confirm = page.getByRole("dialog", { name: "Discard unsaved changes?" });
  await expect(confirm).toBeVisible();
  await confirm.getByRole("button", { name: "Discard changes" }).click();
  await expect(confirm).toHaveCount(0);
  // The header and picker are outside the form's native edit listeners.
  await page.getByRole("link", { name: "Change board icon and color" }).press("Enter");
  await picker.getByRole("button", { name: "Gem", exact: true }).click();
  await page.evaluate(() => (window as unknown as { finishUndo(): void }).finishUndo());
  await expect(confirm).toBeVisible();
  await expect(page.getByTestId("unsaved-sections")).toHaveText("You have unsaved changes in General. Leaving discards them.");
  await expect(picker).toHaveCount(0);
  await confirm.getByRole("button", { name: "Keep editing" }).click();
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.icon).toBe("gem");
});

appearanceTest("appearance: checks the manifest again before writing", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  let hide = false;
  let writes = 0;
  await page.route("**/api/v1/hello", async (route) => {
    if (!hide) return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    const welcome = json.result ?? json;
    welcome.manifest.features = welcome.manifest.features.filter((feature: string) => feature !== "board.appearance");
    await route.fulfill({ response, json });
  });
  await page.route("**/api/v1/rpc", (route) => {
    if (route.request().postDataJSON()?.method === "update_board") writes += 1;
    return route.fallback();
  });
  await openSettings(page, state, board);
  const trigger = appearanceTrigger(page);
  await trigger.click();
  await appearancePicker(page).getByRole("button", { name: "Folder", exact: true }).click();
  hide = true;
  await page.getByTestId("general-save").click();
  await expect(page.getByRole("alert").filter({ hasText: "Board appearance editing is unavailable." })).toBeVisible();
  expect(writes).toBe(0);
  hide = false;
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.icon).toBe("folder");
  expect(writes).toBe(1);
});

appearanceTest("appearance: the header and picker choices wait for a save in progress", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  const trigger = appearanceTrigger(page);
  const picker = appearancePicker(page);
  const save = page.getByTestId("general-save");
  const header = page.getByRole("link", { name: "Change board icon and color" });
  await trigger.click();
  await picker.getByRole("button", { name: "Folder" }).click();

  let releaseWrite!: () => void;
  const hold = () => new Promise<void>((resolve) => { releaseWrite = resolve; });
  let waiting = hold();
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method === "update_board") await waiting;
    await route.fallback();
  });
  const saving = () => page.waitForRequest((request) => request.postDataJSON()?.method === "update_board");
  try {
    const firstWrite = saving();
    await save.click();
    await firstWrite;
    await header.click();
    await expect(picker).toHaveCount(0);
    releaseWrite();
    await expect(page.getByTestId("general-saved")).toBeVisible();

    await page.getByTestId("general-name").fill("New name");
    await trigger.click();
    await picker.getByRole("button", { name: "Reset" }).click();
    waiting = hold();
    const secondWrite = saving();
    // Submit without an outside pointer press, which would dismiss the picker.
    await save.evaluate((el) => (el as HTMLButtonElement).form!.requestSubmit());
    await secondWrite;
    await expect(picker.getByRole("button", { name: "Folder", exact: true })).toBeDisabled();
    releaseWrite();
    await expect(picker.getByRole("button", { name: "Folder", exact: true })).toBeEnabled();
  } finally {
    releaseWrite();
  }
});

appearanceTest("appearance: a racing write keeps the draft until the admin chooses", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  const picker = appearancePicker(page);
  const trigger = appearanceTrigger(page);
  const draft = async (icon: string): Promise<void> => {
    await trigger.click();
    await picker.getByRole("button", { name: icon, exact: true }).click();
  };
  let overwrite: string | undefined;
  let reads = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const method = route.request().postDataJSON()?.method;
    if (method === "get_board") reads += 1;
    if (method === "update_board" && overwrite) {
      const icon = overwrite;
      overwrite = undefined;
      await rpc(state, "update_board", { board, icon, color: "#13579b" });
    }
    await route.fallback();
  });
  const save = page.getByTestId("general-save");
  const conflict = page.getByText("The board icon or color changed.", { exact: true });
  await draft("Folder");
  overwrite = "gem";
  const before = reads;
  const refused = page.waitForResponse((response) =>
    response.status() === 409 && response.request().postDataJSON()?.method === "update_board");
  await save.click();
  expect((await (await refused).json()).error.details).toEqual({ reason: "board_appearance_mismatch" });
  await expect.poll(() => reads).toBeGreaterThan(before);
  await expect(conflict).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.icon).toBe("gem");
  await page.getByRole("button", { name: "Use current" }).click();
  await expect(conflict).toHaveCount(0);
  await expect(save).toBeDisabled();

  await draft("Folder");
  overwrite = "rocket";
  await save.click();
  await expect(conflict).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.icon).toBe("rocket");
  await page.getByRole("button", { name: "Save mine" }).click();
  await expect(conflict).toHaveCount(0);
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board).toMatchObject({ icon: "folder", color: "#13579b" });
});

appearanceTest("appearance: invalid hex does not change the draft and only known icons can be sent", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("searchbox").fill("url(unknown)");
  await expect(picker.getByText("No matching icons.")).toBeVisible();
  await picker.getByRole("searchbox").fill("tree pine");
  await picker.getByRole("button", { name: "Custom color" }).click();
  const hex = picker.getByRole("textbox", { name: "Hex" });
  await hex.fill("#11223344");
  await expect(picker.getByText("Enter a color like #3976cb.")).toBeVisible();
  await expect(page.getByTestId("general-save")).toBeDisabled();
  await hex.fill("#AbC");
  await picker.getByRole("button", { name: "Tree pine", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await expect(picker).toHaveCount(0);
  expect((await rpc(state, "get_board", { board })).board.icon).toBeUndefined();
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  const current = (await rpc(state, "get_board", { board })).board;
  expect([current.icon, current.color]).toEqual(["tree-pine", "#aabbcc"]);

  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Reset", exact: true }).click();
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  const cleared = (await rpc(state, "get_board", { board })).board;
  expect([cleared.icon, cleared.color]).toEqual([undefined, undefined]);
});

appearanceTest("appearance: a save that lands during a same-timeline reload clears the draft instead of conflicting", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();

  let markCommitted!: () => void;
  const committed = new Promise<void>((resolve) => { markCommitted = resolve; });
  let releaseReply!: () => void;
  const holdReply = new Promise<void>((resolve) => { releaseReply = resolve; });
  let releaseSnapshot!: () => void;
  const holdSnapshot = new Promise<void>((resolve) => { releaseSnapshot = resolve; });
  let holdReload = false;
  await page.route("**/api/v1/rpc", async (route) => {
    const method = route.request().postDataJSON()?.method;
    if (method === "update_board") {
      const response = await route.fetch();
      markCommitted();
      await holdReply;
      return route.fulfill({ response });
    }
    if (holdReload && method === "get_board_view") {
      await holdSnapshot;
    }
    return route.fallback();
  });
  try {
    await page.getByTestId("general-save").click();
    await committed;
    holdReload = true;
    const reloading = page.waitForRequest((request) => request.postDataJSON()?.method === "get_board_view");
    await rpc(state, "create_status", { board, kind: "task", name: "Reload during save", category: "active" });
    await reloading;
    const replied = page.waitForResponse((response) => response.request().postDataJSON()?.method === "update_board");
    releaseReply();
    await (await replied).finished();
    releaseSnapshot();
    await expect(page.getByTestId("general-saved")).toBeVisible();
    await expect(page.getByTestId("general-unsaved")).toHaveCount(0);
    await expect(page.getByText("The board icon or color changed.", { exact: true })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Save mine" })).toHaveCount(0);
    expect((await rpc(state, "get_board", { board })).board.icon).toBe("folder");
  } finally {
    releaseReply();
    releaseSnapshot();
  }
});

appearanceTest("appearance: Reset after another actor's icon change keeps the clear draft and restores defaults on Save mine", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  const picker = appearancePicker(page);
  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await expect(page.getByTestId("general-unsaved")).toHaveText("Not saved");

  await rpc(state, "update_board", { board, icon: "gem", color: "#13579b" });
  const conflict = page.getByText("The board icon or color changed.", { exact: true });
  await expect(conflict).toBeVisible();
  await picker.getByRole("button", { name: "Reset", exact: true }).click();
  await expect(conflict).toBeVisible();
  await expect(page.getByTestId("general-unsaved")).toHaveText("Not saved");
  const saveMine = page.getByRole("button", { name: "Save mine" });
  await expect(saveMine).toBeEnabled();
  await saveMine.click();
  await expect(conflict).toHaveCount(0);
  await expect(page.getByTestId("general-saved")).toBeVisible();
  const cleared = (await rpc(state, "get_board", { board })).board;
  expect([cleared.icon, cleared.color]).toEqual([undefined, undefined]);
});

appearanceTest("appearance: own save event arriving before the reply shows no conflict", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await page.getByTestId("general-name").fill("Renamed with icon");

  let releaseReply!: () => void;
  const holdReply = new Promise<void>((resolve) => { releaseReply = resolve; });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method === "update_board") {
      const response = await route.fetch();
      await holdReply;
      return route.fulfill({ response });
    }
    return route.fallback();
  });
  try {
    await page.getByTestId("general-save").click();
    await expect(page.locator("h1.board-name")).toHaveText("Renamed with icon");
    await expect(page.getByText("The board icon or color changed.", { exact: true })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Use current" })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Save mine" })).toHaveCount(0);
    await expect(page.getByTestId("general-save")).toHaveText("Saving…");
    releaseReply();
    await expect(page.getByTestId("general-saved")).toBeVisible();
    await expect(page.getByText("The board icon or color changed.", { exact: true })).toHaveCount(0);
    expect((await rpc(state, "get_board", { board })).board).toMatchObject({ name: "Renamed with icon", icon: "folder" });
  } finally {
    releaseReply();
  }
});

appearanceTest("appearance: a concurrent change during save shows the conflict only after the reply", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();

  let markStarted!: () => void;
  const started = new Promise<void>((resolve) => { markStarted = resolve; });
  let releaseWrite!: () => void;
  const holdWrite = new Promise<void>((resolve) => { releaseWrite = resolve; });
  let intercept = true;
  await page.route("**/api/v1/rpc", async (route) => {
    if (intercept && route.request().postDataJSON()?.method === "update_board") {
      intercept = false;
      markStarted();
      await holdWrite;
    }
    return route.fallback();
  });
  try {
    await page.getByTestId("general-save").click();
    await started;
    await rpc(state, "update_board", { board, name: "Changed by other", icon: "gem" });
    await expect(page.locator("h1.board-name")).toHaveText("Changed by other");
    await expect(page.getByText("The board icon or color changed.", { exact: true })).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Save mine" })).toHaveCount(0);
    releaseWrite();
    await expect(page.getByText("The board icon or color changed.", { exact: true })).toBeVisible();
    await expect(page.getByRole("button", { name: "Use current" })).toBeVisible();
    await expect(page.getByRole("button", { name: "Save mine" })).toBeVisible();
    await page.getByRole("button", { name: "Save mine" }).click();
    await expect(page.getByTestId("general-saved")).toBeVisible();
    expect((await rpc(state, "get_board", { board })).board.icon).toBe("folder");
  } finally {
    releaseWrite();
  }
});

appearanceTest("appearance: a refused save still shows an error when the board changes back before reread", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await picker.getByRole("button", { name: "Close", exact: true }).click();

  let bounce = true;
  await page.route("**/api/v1/rpc", async (route) => {
    if (bounce && route.request().postDataJSON()?.method === "update_board") {
      bounce = false;
      await rpc(state, "update_board", { board, icon: "gem" });
      const response = await route.fetch();
      await rpc(state, "update_board", { board, icon: null });
      return route.fulfill({ response });
    }
    return route.fallback();
  });
  await page.getByTestId("general-save").click();
  const error = page.getByTestId("general-error");
  await expect(error).toBeVisible();
  await expect(error).not.toHaveText("");
  await expect(page.getByText("The board icon or color changed.", { exact: true })).toHaveCount(0);
  await expect(page.getByTestId("general-unsaved")).toHaveText("Not saved");
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  await expect(error).toHaveCount(0);
  expect((await rpc(state, "get_board", { board })).board.icon).toBe("folder");
});

appearanceTest("appearance: hex typing applies only 6-digit values, commits 3-digit on Enter or blur, and disables Save only while the error shows", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  const save = page.getByTestId("general-save");
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Folder", exact: true }).click();
  await expect(save).toBeEnabled();

  const customToggle = picker.getByRole("button", { name: "Custom color" });
  await customToggle.click();
  const hex = picker.getByRole("textbox", { name: "Hex" });
  await hex.fill("");
  await hex.pressSequentially("#12345z");
  await expect(picker.getByText("Enter a color like #3976cb.")).toBeVisible();
  await expect(save).toBeDisabled();

  await customToggle.click();
  await expect(picker.getByText("Enter a color like #3976cb.")).toHaveCount(0);
  await expect(save).toBeEnabled();
  await customToggle.click();
  await expect(picker.getByText("Enter a color like #3976cb.")).toBeVisible();
  await expect(save).toBeDisabled();

  await page.keyboard.press("Escape");
  await expect(picker).toHaveCount(0);
  await expect(save).toBeEnabled();
  await save.click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  const savedAfterBad = (await rpc(state, "get_board", { board })).board;
  expect([savedAfterBad.icon, savedAfterBad.color]).toEqual(["folder", undefined]);

  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Custom color" }).click();
  await hex.fill("");
  await hex.pressSequentially("#0f8");
  await expect(save).toBeDisabled();
  await hex.press("Enter");
  await expect(save).toBeEnabled();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await save.click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.color).toBe("#00ff88");

  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Custom color" }).click();
  await hex.fill("");
  await hex.pressSequentially("#123456");
  await expect(save).toBeEnabled();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await save.click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.color).toBe("#123456");

  await appearanceTrigger(page).click();
  await picker.getByRole("button", { name: "Custom color" }).click();
  await hex.fill("");
  await hex.pressSequentially("#abc");
  await expect(save).toBeDisabled();
  await hex.press("Tab");
  await expect(save).toBeEnabled();
  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await save.click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.color).toBe("#aabbcc");
});

appearanceTest("appearance: dragging past the color area edge captures the pointer and clamps to the edge", async ({ page, appearanceBoard: board }) => {
  const state = readState();
  await openSettings(page, state, board);
  await appearanceTrigger(page).click();
  const picker = appearancePicker(page);
  await picker.getByRole("button", { name: "Custom color" }).click();
  const plane = picker.getByRole("button", { name: "Saturation and brightness" });
  const hex = picker.getByRole("textbox", { name: "Hex" });
  const box = (await plane.boundingBox())!;

  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width + 120, box.y + box.height + 120, { steps: 1 });
  await expect(hex).toHaveValue("#000000");
  await page.mouse.move(box.x - 120, box.y - 120, { steps: 1 });
  await expect(hex).toHaveValue("#ffffff");
  await page.mouse.up();
  await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
  await expect(hex).toHaveValue("#ffffff");

  await picker.getByRole("button", { name: "Close", exact: true }).click();
  await page.getByTestId("general-save").click();
  await expect(page.getByTestId("general-saved")).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.color).toBe("#ffffff");
});
