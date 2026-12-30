import { type Page } from "@playwright/test";
import { test, expect, quietRoutes } from "../backstop";
import {
  admin,
  authorize,
  blockLiveUpdates,
  boardUrl,
  column,
  createBoard,
  createTask,
  dragCard,
  frames,
  getItem,
  holdBoardStream,
  joinBoard,
  moveItem,
  newAgent,
  openBoard,
  pickItemAction,
  readState,
  rpc,
  uniqueSlug,
  upload,
  waitForDrag,
} from "../helpers";
import { SEED } from "../rpc";

const TASK_COLUMNS = ["Backlog", "Queued", "In Progress", "In Review", "Blocked", "Done"];
const PROJECT_COLUMNS = ["Planned", "Active", "In Review", "Blocked", "Done"];

const card = (page: Page, reference: string) => page.locator(`article.card[data-ref="${reference}"]`);
const total = (page: Page, name: string) => column(page, name).locator(".column-total");
const columnNames = (page: Page) =>
  page.locator("section.column").evaluateAll((nodes) => nodes.map((node) => node.getAttribute("data-status-name")));

test("tabs share event streams and receive board and inbox updates", async ({ page, context }) => {
  const state = readState();
  const slug = await createBoard(state, "shared-streams");
  const { item } = await createTask(state, slug, "Before update", { status: "Queued" });
  const reader = await newAgent(state, "shared-streams-reader", "human");
  const sender = await newAgent(state, "shared-streams-sender");
  await joinBoard(state, slug, reader);
  const reference = `${slug}#${item.number}`;
  const tabs = [page];
  const inbox = (tab: Page) => tab.getByTestId("inbox-toggle");
  const ready = async (tab: Page) => {
    await expect(tab.getByTestId("connection")).toHaveAttribute("data-state", "live");
    await expect(inbox(tab)).toHaveAttribute("data-stream", "live");
  };

  for (let index = 0; index < 3; index += 1) {
    const tab = tabs[index] ?? await context.newPage();
    if (tab !== page) tabs.push(tab);
    await openBoard(tab, state, slug, reader);
    await ready(tab);
  }

  await page.evaluate((boardId: string) => {
    localStorage.setItem("board.unified.boards", JSON.stringify([boardId]));
  }, item.board_id);
  for (let index = 3; index < 8; index += 1) {
    const tab = await context.newPage();
    tabs.push(tab);
    const url = index % 2 === 0 ? `${state.httpUrl}/#/unified` : `${boardUrl(state, slug)}/i/${item.number}`;
    await tab.goto(url, { timeout: 8_000 });
    await expect(card(tab, reference)).toHaveText(/Before update/);
    if (index % 2 !== 0) await expect(tab.getByTestId("item-title")).toHaveText("Before update");
    await ready(tab);
  }

  const fullPage = (index: number) => index >= 3 && index % 2 !== 0;
  for (const [index, tab] of tabs.entries()) {
    if (fullPage(index)) continue;
    await inbox(tab).click();
    await expect(tab.getByTestId("inbox-panel")).toBeVisible();
  }

  const { unread } = await rpc(state, "inbox_counts", {}, reader);
  await rpc(state, "update_item", { item: reference, title: "After update" });
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: "Shared streams", body: "One inbox event." }, sender);
  await Promise.all(tabs.map(async (tab, index) => {
    await expect(card(tab, reference)).toHaveText(/After update/);
    if (index >= 3 && index % 2 !== 0) await expect(tab.getByTestId("item-title")).toHaveText("After update");
    await expect(inbox(tab)).toHaveAttribute("data-unread", String(unread + 1));
    if (!fullPage(index)) await expect(tab.getByTestId("inbox-panel").getByText("Shared streams", { exact: true })).toBeVisible();
  }));

  const isBoardStream = (url: URL) => url.pathname === "/api/v1/events";
  await context.route(isBoardStream, (route) => route.abort());
  const reopened = context.waitForEvent("response", {
    predicate: (response) => response.ok() && new URL(response.url()).pathname === "/api/v1/inbox/events",
    timeout: 10_000,
  });
  await page.close();
  const response = await reopened;
  const replacement = response.frame().page();
  expect(tabs.slice(2)).toContain(replacement);
  await context.unroute(isBoardStream);
  // No short read and no snapshot reload on this tab: only the observed stream can show the update.
  await replacement.route("**/api/v1/rpc", (route) => route.abort());
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: "After slot reuse", body: "Another inbox event." }, sender);
  await Promise.all(tabs.map(async (tab, index) => {
    if (tab === page) return;
    await expect(inbox(tab)).toHaveAttribute("data-unread", String(unread + 2));
    if (!fullPage(index)) await expect(tab.getByTestId("inbox-panel").getByText("After slot reuse", { exact: true })).toBeVisible();
  }));
  await replacement.unroute("**/api/v1/rpc");
  await rpc(state, "update_item", { item: reference, title: "After slot reuse" });
  await Promise.all(tabs.map(async (tab, index) => {
    if (tab === page) return;
    await expect(card(tab, reference)).toHaveText(/After slot reuse/);
    if (fullPage(index)) {
      await expect(tab.getByTestId("item-title")).toHaveText("After slot reuse");
      await tab.getByTestId("item-close").click();
      await inbox(tab).click();
      for (const subject of ["Shared streams", "After slot reuse"]) {
        await expect(tab.getByTestId("inbox-panel").getByText(subject, { exact: true })).toBeVisible();
      }
    }
  }));
});

test("the task view renders the task columns, seeded cards and literal text", async ({ page }) => {
  const state = readState();
  await openBoard(page, state, SEED.board);
  await expect(page.locator("main.board")).toHaveAttribute("data-kind", "task");
  await expect.poll(() => columnNames(page)).toEqual(TASK_COLUMNS);
  await expect(total(page, "Backlog")).toHaveAttribute("data-total", "1");
  await expect(total(page, "Queued")).toHaveAttribute("data-total", "1");
  await expect(total(page, "Done")).toHaveAttribute("data-total", "1");
  for (const name of ["In Progress", "In Review", "Blocked"]) await expect(total(page, name)).toHaveAttribute("data-total", "0");
  // Only tasks: the board's projects are in the other view.
  await expect(page.locator("article.card")).toHaveCount(3);
  await expect(page.locator('article.card[data-kind="project"]')).toHaveCount(0);

  const literal = card(page, "e2e#3");
  await expect(literal.locator(".card-title")).toHaveText("<img src=x onerror=alert(1)> literal");
  await expect(literal.locator("img")).toHaveCount(0);
  await expect(card(page, "e2e#4").locator(".card-ref")).toHaveText("e2e#4");
  await expect(page.locator('[data-testid="join-prompt"]')).toHaveCount(0);
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "true");
});

test("the project view renders the project columns, owners and task progress", async ({ page }) => {
  const state = readState();
  await openBoard(page, state, SEED.board);
  await page.locator('[data-testid="kind-toggle"] a[data-kind="project"]').click();
  await expect(page.locator('main.board[data-kind="project"][data-loaded="true"]')).toBeVisible();
  await expect.poll(() => new URL(page.url()).hash).toBe(`#/b/${SEED.board}/projects`);
  await expect.poll(() => columnNames(page)).toEqual(PROJECT_COLUMNS);
  await expect(page.locator("article.card")).toHaveCount(2);
  await expect(page.locator('article.card[data-kind="task"]')).toHaveCount(0);

  const release = column(page, "Active").locator('article.card[data-ref="e2e#1"]');
  await expect(release.locator(".card-title")).toHaveText("Release 1.0");
  await expect(release.locator(".owner")).toHaveText(`@${SEED.builder}`);
  // One of its two tasks is done: one open of two.
  await expect(release.locator(".progress")).toHaveAttribute("data-progress", "1/2");
  await expect(release.locator(".progress")).toHaveText("1/2 open");
  await expect(release.locator(".label")).toHaveText(["feature"]);
  await expect(column(page, "Planned").locator('article.card[data-ref="e2e#2"] .progress')).toHaveAttribute("data-progress", "0/0");

  // The project view's label filter offers no task-only label.
  await expect(page.locator('[data-testid="label-filter"] option')).not.toContainText(["ui"]);
  await expect(page.locator('[data-testid="project-filter"]')).toHaveCount(0);

  // And back to the task view.
  await page.locator('[data-testid="kind-toggle"] a[data-kind="task"]').click();
  await expect(page.locator('main.board[data-kind="task"][data-loaded="true"]')).toBeVisible();
  await expect.poll(() => columnNames(page)).toEqual(TASK_COLUMNS);
});

test("the label and project filters narrow the task view", async ({ page }) => {
  const state = readState();
  await openBoard(page, state, SEED.board);
  await expect(page.locator("article.card")).toHaveCount(3);
  const labels = page.locator('[data-testid="label-filter"]');
  // Grouped labels name their group.
  await expect(labels.locator("option")).toContainText(["All labels", "type › bug", "type › feature", "literal", "ui"]);

  await labels.selectOption({ label: "type › bug" });
  await expect(page.locator("article.card")).toHaveCount(1);
  await expect(card(page, "e2e#4")).toBeVisible();
  // Totals stay the board's; the shown count says how many match.
  await expect(total(page, "Queued")).toHaveText("1/1");
  await expect(total(page, "Backlog")).toHaveText("0/1");
  await expect(total(page, "Backlog")).toHaveAttribute("data-total", "1");

  await labels.selectOption({ label: "literal" });
  await expect(page.locator("article.card")).toHaveCount(1);
  await expect(card(page, "e2e#3")).toBeVisible();

  await page.locator('[data-testid="clear-filters"]').click();
  await expect(page.locator("article.card")).toHaveCount(3);

  const projects = page.locator('[data-testid="project-filter"]');
  await expect(projects.locator("option")).toContainText(["All projects", "No project", "#1 Release 1.0", "#2 Docs refresh"]);
  await projects.selectOption({ label: "#1 Release 1.0" });
  await expect(page.locator("article.card")).toHaveCount(2);
  await expect(card(page, "e2e#4")).toBeVisible();
  await expect(card(page, "e2e#5")).toBeVisible();
  await projects.selectOption({ label: "No project" });
  await expect(page.locator("article.card")).toHaveCount(1);
  await expect(card(page, "e2e#3")).toBeVisible();
  await projects.selectOption({ label: "All projects" });
  await expect(page.locator("article.card")).toHaveCount(3);
});

test("a claimed card shows its owner's activity, live after a heartbeat, and the stale filter hides it while fresh", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "active");
  const builder = await newAgent(state, "active-builder");
  await joinBoard(state, board, builder);
  const claimed = await createTask(state, board, "Claimed", { status: "Backlog" });
  const unowned = await createTask(state, board, "Unowned", { status: "Backlog" });
  const ref = `${board}#${claimed.item.number}`;
  await rpc(state, "claim_item", { item: ref }, builder);

  await openBoard(page, state, board);
  const claimedCard = card(page, ref);
  const active = claimedCard.locator('[data-testid="owner-active"]');
  await expect(active).toHaveText(/^active (now|\d+m ago)$/);
  await expect(card(page, `${board}#${unowned.item.number}`).locator('[data-testid="owner-active"]')).toHaveCount(0);
  const before = Number(await active.getAttribute("data-active-at"));
  const version = (await claimedCard.getAttribute("data-version")) ?? "";

  // A heartbeat arrives as `owner_activity`: the time moves, the version does not.
  await rpc(state, "heartbeat_item", { item: ref }, builder);
  await expect.poll(async () => Number(await active.getAttribute("data-active-at"))).toBeGreaterThan(before);
  await expect(claimedCard).toHaveAttribute("data-version", version);

  // Neither a fresh owner nor an unowned card is stale.
  await page.locator('[data-testid="stale-filter"]').selectOption({ label: "1h" });
  await expect(page.locator("article.card")).toHaveCount(0);
  await page.locator('[data-testid="clear-filters"]').click();
  await expect(page.locator("article.card")).toHaveCount(2);

  // The item panel shows it too, with the absolute time in its title.
  await claimedCard.click();
  const panelActive = page.locator('[data-testid="item-owner-active"]');
  await expect(panelActive).toHaveText(/^active (now|\d+m ago)$/);
  await expect(panelActive).toHaveAttribute("title", /\d/);
});

test("presence: an owner's dot turns active when it opens a stream, and the Members panel lists it first", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "presence");
  // Never seen: registered, then named as an owner by the human (no request of its own yet).
  const member = await newAgent(state, "a-presence");
  // Sorts before it by name, but disabled: active members come first.
  const gone = await newAgent(state, "a-0-presence");
  const task = await createTask(state, board, "Presence", { status: "Backlog", owner: member.agent.id });
  const ref = `${board}#${task.item.number}`;

  await openBoard(page, state, board);
  const dot = card(page, ref).locator('[data-testid="presence-dot"]');
  await expect(dot).toHaveAttribute("data-state", "inactive");
  await expect(dot).toHaveAttribute("title", "never seen");

  // The member opens its inbox stream: a presence frame turns the dot active, live.
  const stream = new AbortController();
  try {
    const response = await fetch(`${state.httpUrl}/api/v1/inbox/events`, {
      headers: { Authorization: `Bearer ${member.token}`, "Board-Protocol": "4", Accept: "text/event-stream" },
      signal: stream.signal,
    });
    expect(response.status).toBe(200);
    await expect(dot).toHaveAttribute("data-state", "active");
    await expect(dot).toHaveAttribute("title", "active");
    await expect(dot).toHaveAttribute("aria-label", `@${member.agent.name}: active`);

    await joinBoard(state, board, member);
    await joinBoard(state, board, gone);
    await admin(state, "disable_agent", { agent: gone.agent.id });
    await page.locator('[data-testid="members-toggle"]').click();
    const rows = page.locator('[data-testid="member-row"]');
    await expect(rows.first()).toHaveAttribute("data-agent", member.agent.id);
    await expect(rows.first().locator('[data-testid="presence-dot"]')).toHaveAttribute("data-state", "active");
    await expect(rows.last()).toHaveAttribute("data-agent", gone.agent.id);
    await expect(rows.last().locator('[data-testid="member-status"]')).toHaveText("disabled");
  } finally {
    stream.abort();
  }
});

test("members: a degraded push channel shows the warning mark with its words; no delivery shows no mark", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery");
  const failing = await newAgent(state, "a-push-failing");
  const unknown = await newAgent(state, "a-push-unknown");
  await joinBoard(state, board, failing);
  await joinBoard(state, board, unknown);
  // A degraded channel needs failed deliveries over minutes: the test sets the
  // summary on the daemon's real answer, and removes it for the other member
  // (absent: not visible to the reader, or an older daemon).
  const failedAt = Date.now() - 2 * 60 * 60 * 1000;
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string } | null;
    if (body?.method !== "list_members") return route.continue();
    const response = await route.fetch();
    const json = (await response.json()) as { ok: boolean; result?: { items: { agent: { id: string }; delivery?: unknown }[] } };
    for (const member of json.result?.items ?? []) {
      if (member.agent.id === failing.agent.id) member.delivery = { reachable: false, state: "degraded", last: { result: "failed", at: failedAt } };
      if (member.agent.id === unknown.agent.id) delete member.delivery;
    }
    await route.fulfill({ response, json });
  });
  await openBoard(page, state, board);
  await page.locator('[data-testid="members-toggle"]').click();
  const row = (id: string) => page.locator(`[data-testid="member-row"][data-agent="${id}"]`);
  const mark = row(failing.agent.id).locator('[data-testid="delivery-mark"]');
  await expect(mark).toHaveAttribute("data-mark", "failing");
  await expect(mark).toHaveAttribute("title", "Push failing · last delivery failed 2h ago");
  await expect(mark).toHaveAttribute("aria-label", "Push failing · last delivery failed 2h ago");
  await expect(row(unknown.agent.id)).toBeVisible();
  await expect(row(unknown.agent.id).locator('[data-testid="delivery-mark"]')).toHaveCount(0);
});

test("the instructions panel shows the board's instructions as text, with their version", async ({ page }) => {
  const state = readState();
  await openBoard(page, state, SEED.board);
  await expect(page.locator('[data-testid="instructions-panel"]')).toHaveCount(0);
  await page.locator('[data-testid="instructions-toggle"]').click();
  const panel = page.locator('[data-testid="instructions-panel"]');
  await expect(panel).toBeVisible();
  await expect(panel.locator('[data-testid="instructions-version"]')).toHaveText("Version 1");
  await expect(panel.locator('[data-testid="instructions-text"]')).toContainText("Claim a task before you edit it.");
  await expect(panel.locator('[data-testid="instructions-text"]')).toContainText("<b>raw html stays text</b>");
  await expect(panel.locator("b")).toHaveCount(0);
  await panel.getByRole("button", { name: "Close instructions" }).click();
  await expect(panel).toHaveCount(0);
});

test("instructions edited over RPC re-render the open panel with the new version", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "instr", { instructions: "First process." });
  await openBoard(page, state, board);
  await page.locator('[data-testid="instructions-toggle"]').click();
  const panel = page.locator('[data-testid="instructions-panel"]');
  await expect(panel.locator('[data-testid="instructions-text"]')).toHaveText("First process.");
  await rpc(state, "update_board", { board, instructions: "Second process." });
  await expect(panel.locator('[data-testid="instructions-text"]')).toHaveText("Second process.");
  await expect(panel.locator('[data-testid="instructions-version"]')).toHaveText("Version 2");
});

test("applies another agent's create and move events without a reload", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "live");
  await openBoard(page, state, board);
  await expect(total(page, "Queued")).toHaveAttribute("data-total", "0");
  const other = await newAgent(state, "live-writer");
  await joinBoard(state, board, other);
  const created = await createTask(state, board, "Created by another agent", { status: "Queued", owner: other.agent.name }, other);
  const reference = `${board}#${created.item.number}`;
  await expect(card(page, reference).locator(".card-title")).toHaveText("Created by another agent");
  await expect(card(page, reference).locator(".owner")).toHaveText(`@${other.agent.name}`);
  await expect(total(page, "Queued")).toHaveAttribute("data-total", "1");
  await moveItem(state, reference, "In Review", other);
  await expect(column(page, "In Review").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  await expect(total(page, "Queued")).toHaveAttribute("data-total", "0");
  await expect(total(page, "In Review")).toHaveAttribute("data-total", "1");
});

test("label create, update and delete re-render the chips live", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "labels");
  await rpc(state, "create_label", { board, name: "backend", color: "#2f9e5b" });
  const created = await createTask(state, board, "Labelled", { status: "Backlog", labels: ["backend"] });
  const chip = card(page, `${board}#${created.item.number}`).locator(".label");
  await openBoard(page, state, board);
  await expect(chip).toHaveText(["backend"]);

  await rpc(state, "update_label", { board, label: "backend", name: "server", color: "#d38a12" });
  await expect(chip).toHaveText(["server"]);
  await expect.poll(() => chip.evaluate((node) => getComputedStyle(node).getPropertyValue("--label").trim())).toBe("#d38a12");

  // A label created later (and applied by name) shows as soon as both events land.
  await rpc(state, "create_label", { board, name: "urgent-fix", color: "#c92a2a" });
  await rpc(state, "update_item", { item: `${board}#${created.item.number}`, add_labels: ["urgent-fix"] });
  await expect(chip).toHaveText(["server", "urgent-fix"]);
  await expect(page.locator('[data-testid="label-filter"] option')).toContainText(["server", "urgent-fix"]);

  await rpc(state, "delete_label", { board, label: "server" });
  await expect(chip).toHaveText(["urgent-fix"]);
  await expect(page.locator('[data-testid="label-filter"] option')).not.toContainText(["server"]);
});

test("moves a card by mouse drag and applies each column total once", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "drag");
  const created = await createTask(state, board, "Mouse drag source", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  await openBoard(page, state, board);
  const targetTotal = total(page, "Queued");
  await page.evaluate(() => {
    const element = document.querySelector<HTMLElement>('section.column[data-status-name="Queued"] .column-total');
    if (!element) throw new Error("Queued total not found");
    element.dataset.e2eSeen = element.dataset.total ?? "";
    new MutationObserver(() => {
      const observed = element.dataset.e2eSeen ?? "";
      element.dataset.e2eSeen = `${observed},${element.dataset.total ?? ""}`;
    }).observe(element, { attributes: true, attributeFilter: ["data-total"] });
  });
  await dragCard(page, reference, "Queued");
  const movedCard = column(page, "Queued").locator(`article.card[data-ref="${reference}"]`);
  await expect(movedCard).toBeVisible();
  await expect(movedCard).not.toHaveClass(/pending/);
  await expect(targetTotal).toHaveAttribute("data-total", "1");
  await expect.poll(() => targetTotal.getAttribute("data-e2e-seen")).toContain("1");
  const server = await getItem(state, reference);
  await expect(movedCard).toHaveAttribute("data-version", String(server.item.version));
  const observations = (await targetTotal.getAttribute("data-e2e-seen"))?.split(",") ?? [];
  expect(observations.filter((value) => value === "1")).toHaveLength(1);
  expect(observations).not.toContain("2");
  await expect(total(page, "Backlog")).toHaveAttribute("data-total", "0");
  expect(server.item.status_id).toBe(await column(page, "Queued").getAttribute("data-status"));
});

test("rejects a stale drag, refreshes the card and shows a conflict toast", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "stale");
  const created = await createTask(state, board, "Stale drag source", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  await blockLiveUpdates(page);
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  // A second agent moves the card under the UI, which has no live stream.
  const mover = await newAgent(state, "stale-mover");
  await joinBoard(state, board, mover);
  const moved = await moveItem(state, reference, "Done", mover);
  expect(moved.item.version).toBeGreaterThan(created.item.version);
  const doneId = await column(page, "Done").getAttribute("data-status");
  await dragCard(page, reference, "In Review");
  await expect(page.locator('[data-testid="toast"]')).toContainText("changed meanwhile");
  await expect(column(page, "Done").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  const server = await getItem(state, reference);
  expect(server.item.status_id).toBe(doneId);
});

test("a human who is not a member sees the instructions, joins, and can then move a card", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "join", { instructions: "Join first.\nThen claim one task at a time." });
  const created = await createTask(state, board, "Move me after joining", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  const visitor = await newAgent(state, "visitor", "human");
  const moves: string[] = [];
  page.on("request", (request) => {
    if (request.url().endsWith("/api/v1/rpc") && request.postData()?.includes('"move_item"')) moves.push(request.method());
  });
  await openBoard(page, state, board, visitor);

  const prompt = page.locator('[data-testid="join-prompt"]');
  await expect(prompt).toBeVisible();
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "false");
  await expect(page.getByTestId("new-item")).toHaveCount(0);
  await expect(page.getByTestId("column-new")).toHaveCount(0);
  await page.keyboard.press("c");
  await expect(page.getByTestId("create-item")).toHaveCount(0);
  await prompt.getByRole("button", { name: "Read instructions" }).click();
  const instructions = page.getByTestId("instructions-panel");
  await expect(instructions.getByTestId("instructions-text")).toHaveText("Join first.\nThen claim one task at a time.");
  await instructions.getByRole("button", { name: "Close instructions" }).click();
  await expect(prompt.locator('[data-testid="join-board"]')).toHaveText("Join board");

  // Drag-and-drop is off until joining: the card stays and nothing is sent.
  await dragCard(page, reference, "Queued");
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  await expect(page.locator(".drop-line")).toHaveCount(0);
  expect(moves).toEqual([]);

  await prompt.locator('[data-testid="join-board"]').click();
  await expect(prompt).toHaveCount(0);
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "true");
  const members = await rpc(state, "list_members", { board });
  expect(members.items.map((member: { agent: { id: string } }) => member.agent.id)).toContain(visitor.agent.id);

  await dragCard(page, reference, "Queued");
  const moved = column(page, "Queued").locator(`article.card[data-ref="${reference}"]`);
  await expect(moved).toBeVisible();
  await expect(moved).not.toHaveClass(/pending/);
  const server = await getItem(state, reference);
  expect(server.item.status_id).toBe(await column(page, "Queued").getAttribute("data-status"));
  expect(moves).toHaveLength(1);
});

test("an open create form waits for board membership and keeps the draft", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pending-membership");
  const visitor = await newAgent(state, "visitor", "human");
  let releaseMembers!: () => void;
  const holdMembers = new Promise<void>((resolve) => { releaseMembers = resolve; });
  const creates: string[] = [];
  await page.route("**/api/v1/rpc", async (route) => {
    const method = route.request().postDataJSON()?.method;
    if (method === "list_members") await holdMembers;
    if (method === "create_item") creates.push(method);
    await route.continue();
  });

  const dialog = page.getByTestId("create-item");
  const title = dialog.getByTestId("create-title");
  const description = dialog.getByTestId("create-description");
  const submit = dialog.getByTestId("create-submit");
  try {
    await openBoard(page, state, board, visitor);
    await expect(page.locator("main.board")).toHaveAttribute("data-member", "unknown");
    await page.getByTestId("new-item").click();
    await title.fill("Draft task");
    await description.fill("Keep these details.");
  } finally {
    releaseMembers();
  }
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "false");
  await expect(submit).toBeDisabled();
  const join = dialog.getByRole("button", { name: "Join board" });
  await expect(join, "Join is primary when the create form requires membership").toHaveAttribute("data-variant", "primary");
  await expect(submit).toHaveAttribute("data-variant", "secondary");
  await description.press("ControlOrMeta+Enter");
  await dialog.evaluate((form: HTMLFormElement) => form.requestSubmit());
  await frames(page);
  expect(creates).toHaveLength(0);

  await join.click();
  await expect(submit).toBeEnabled();
  await expect(submit).toHaveAttribute("data-variant", "primary");
  await expect(title).toHaveValue("Draft task");
  await expect(description).toHaveValue("Keep these details.");
  await submit.click();
  await expect(page.getByTestId("item-title")).toHaveText("Draft task");
  expect(creates).toHaveLength(1);
});

test("an open move dialog rejoins the source board in place", async ({ page }) => {
  const state = readState();
  const source = await createBoard(state, "move-source");
  const target = await createBoard(state, "move-destination");
  const visitor = await newAgent(state, "mover", "human");
  await joinBoard(state, source, visitor);
  await joinBoard(state, target, visitor);
  const targetId = (await rpc(state, "get_board", { board: target })).board.id;
  const { item } = await createTask(state, source, "Task with a move draft", { status: "Queued" }, visitor);
  const moves: string[] = [];
  page.on("request", (request) => {
    if (request.url().endsWith("/api/v1/rpc") && request.postDataJSON()?.method === "move_item_board") moves.push(request.method());
  });
  await openBoard(page, state, source, visitor);
  await card(page, `${source}#${item.number}`).click();
  const panel = page.getByTestId("item-panel");
  const dialog = page.getByTestId("move-board");
  const submit = dialog.getByTestId("move-board-submit");
  const join = dialog.getByRole("button", { name: "Join board", exact: true });
  const openMove = async () => {
    await waitForDrag(card(page, `${source}#${item.number}`));
    await panel.getByTestId("item-board").click();
    await dialog.getByTestId("move-board-target").click();
    await page.keyboard.type(target);
    await page.locator(`.ui-menu-row[data-row-id="${targetId}"]`).click();
    await expect(submit).toBeEnabled();
  };
  await openMove();
  await submit.focus();
  await rpc(state, "leave_board", { board: source }, visitor);
  await expect(join, "Focus moves from disabled Move to Join board").toBeFocused();
  await page.keyboard.press("Tab");
  expect(await dialog.evaluate((element) => element.contains(document.activeElement))).toBe(true);
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(panel).toBeFocused();
  await panel.getByTestId("item-join").getByRole("button", { name: "Join board" }).click();

  await openMove();
  const message = dialog.getByTestId("move-board-message");
  await message.fill("Keep the move draft");

  await rpc(state, "leave_board", { board: source }, visitor);
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "false");
  await expect(submit).toBeDisabled();
  await message.press("ControlOrMeta+Enter");
  await dialog.evaluate((form: HTMLFormElement) => form.requestSubmit());
  await frames(page);
  expect(moves).toHaveLength(0);
  await expect(join, "The open move dialog offers Join board").toBeVisible();
  await join.click();
  await expect(submit).toBeEnabled();
  await expect.poll(() => dialog.evaluate((element) => element.contains(document.activeElement))).toBe(true);
  await expect(message).toHaveValue("Keep the move draft");
  await expect(dialog).toHaveAttribute("data-target", target);
  await submit.click();
  await expect(dialog).toHaveCount(0);
  await expect(page).toHaveURL(`${boardUrl(state, target)}/i/1`);
  expect(moves).toHaveLength(1);
});

test("an attachment tree keeps inactive row actions out of Tab order after rejoining", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "attachment-membership");
  const visitor = await newAgent(state, "uploader", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Task with files");
  const ref = `${board}#${item.number}`;
  for (const name of ["first.txt", "second.txt"]) {
    await upload(state, { item: ref, name, type: "text/plain" }, Buffer.from(name), visitor);
  }

  await openBoard(page, state, board, visitor);
  await card(page, ref).click();
  const panel = page.getByTestId("item-panel");
  const tree = panel.getByRole("tree", { name: "Attachments" });
  const first = tree.getByRole("treeitem", { name: "first.txt", exact: true });
  const second = tree.getByRole("treeitem", { name: "second.txt", exact: true });
  const firstRemove = first.getByTestId("attachment-remove");
  const secondRemove = second.getByTestId("attachment-remove");
  await first.focus();
  await expect(firstRemove).toHaveAttribute("tabindex", "0");
  await expect(secondRemove).toHaveAttribute("tabindex", "-1");

  await rpc(state, "leave_board", { board }, visitor);
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  await expect(join).toBeVisible();
  await expect(tree.getByTestId("attachment-remove")).toHaveCount(0);
  await expect(second.getByTestId("attachment-open")).toBeEnabled();
  await expect(second.getByTestId("attachment-download")).toBeEnabled();
  await join.click();
  await expect(join).toHaveCount(0);
  await expect(secondRemove, "The inactive attachment Remove stays out of the Tab order after rejoining").toHaveAttribute("tabindex", "-1");
  await expect(firstRemove).toHaveAttribute("tabindex", "0");

  await first.focus();
  await page.keyboard.press("ArrowDown");
  await expect(second).toBeFocused();
  await expect(secondRemove).toHaveAttribute("tabindex", "0");
  await expect(firstRemove).toHaveAttribute("tabindex", "-1");
});

test("a focused read-only peek in Unified blocks property shortcuts on a hovered card", async ({ page }) => {
  const state = readState();
  const readable = await createBoard(state, "peek-read");
  const writable = await createBoard(state, "peek-write");
  const visitor = await newAgent(state, "peek-visitor", "human");
  await joinBoard(state, writable, visitor);
  await joinBoard(state, readable, visitor);
  const { item: previewed } = await createTask(state, readable, "Read this task", { status: "Queued" });
  const { item: hovered } = await createTask(state, writable, "Writable task", { status: "Backlog" });
  const writableRef = `${writable}#${hovered.number}`;
  await authorize(page, state, visitor);
  await page.addInitScript((boards) => {
    localStorage.setItem("board.unified.boards", JSON.stringify(boards));
  }, [previewed.board_id, hovered.board_id]);
  await page.goto(`${state.httpUrl}/#/unified`);

  const writableCard = card(page, writableRef);
  await writableCard.press("a");
  await expect(page.getByTestId("owner-menu")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("owner-menu")).toHaveCount(0);
  await card(page, `${readable}#${previewed.number}`).press("Space");
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-layout", "peek");
  const comment = panel.getByTestId("comment-text");
  await comment.fill("Keep this draft");
  await writableCard.hover();
  await expect(comment).toBeFocused();
  await rpc(state, "leave_board", { board: readable }, visitor);
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  await expect(join).toBeVisible();
  const assigned = page.waitForRequest(
    (request) => request.url().endsWith("/api/v1/rpc") && request.postDataJSON()?.method === "set_owner",
    { timeout: 1500 },
  ).then(() => true, (error) => {
    if (error.name !== "TimeoutError") throw error;
    return false;
  });
  await page.keyboard.press("i");
  expect(await assigned, "Typing after the composer closes does not assign the hovered card").toBe(false);
  await expect(panel).toBeFocused();
  await join.focus();
  await page.keyboard.press("i");
  await frames(page);
  expect((await getItem(state, writableRef)).item.owner).toBeUndefined();
  await join.click();
  await expect(comment).toHaveText("Keep this draft");
  await writableCard.press("i");
  await expect.poll(async () => (await getItem(state, writableRef)).item.owner?.id).toBe(visitor.agent.id);
});

test("a board peek keeps focus when membership removes the comment composer", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "board-peek");
  const visitor = await newAgent(state, "peek-visitor", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Task with a comment draft", { status: "Queued" });
  await openBoard(page, state, board, visitor);
  await card(page, `${board}#${item.number}`).press("Space");
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-layout", "peek");
  // The create form hands focus back to the peek that opened it.
  await panel.focus();
  await page.keyboard.press("c");
  await expect(page.getByTestId("create-item")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("create-item")).toHaveCount(0);
  await expect(panel).toBeFocused();
  const comment = panel.getByTestId("comment-text");
  await comment.fill("Keep this draft");
  await expect(comment).toBeFocused();

  await rpc(state, "leave_board", { board }, visitor);
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  await expect(join).toBeVisible();
  await expect(comment).toHaveCount(0);
  await expect(panel, "Focus stays in the board peek after the composer is removed").toBeFocused();
  await join.click();
  await expect(comment).toHaveText("Keep this draft");
});

test("a sub-task batch stops between requests after the viewer leaves", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "subtask-membership");
  const visitor = await newAgent(state, "subtask-visitor", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Parent task");
  const sent: string[] = [];
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  let firstCreated!: (ok: boolean) => void;
  const firstReply = new Promise<boolean>((resolve) => { firstCreated = resolve; });
  await page.route("**/api/v1/rpc", async (route) => {
    const call = route.request().postDataJSON();
    if (call?.method !== "create_item" || call.params?.parent !== item.id) return route.continue();
    sent.push(call.params.title);
    if (sent.length !== 1) return route.continue();
    const response = await route.fetch();
    const result = await response.json() as { ok: boolean };
    firstCreated(response.ok() && result.ok);
    await held;
    await route.fulfill({ response });
  });
  const batch = page.getByTestId("subtasks-several");
  const panel = page.getByTestId("item-panel");
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  try {
    await openBoard(page, state, board, visitor);
    await card(page, `${board}#${item.number}`).click();
    await panel.getByTestId("subtasks-add").click();
    const title = panel.getByTestId("subtasks-add-title");
    await title.fill("Inline draft");
    await title.evaluate((element) => {
      const data = new DataTransfer();
      data.setData("text/plain", "First child\nSecond child");
      element.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
    });
    await batch.getByRole("button", { name: "Create" }).click();
    expect(await firstReply, "The first request must succeed before leaving").toBe(true);
    await rpc(state, "leave_board", { board }, visitor);
    await expect(join).toBeVisible();
  } finally {
    release();
  }
  await expect(panel.getByTestId("item-notice")).toContainText("Created 1 of 2 sub-tasks");
  expect(sent, "The batch does not dispatch a second request after leaving").toEqual(["First child"]);
  await expect(batch).toHaveCount(0);
  await expect(panel.getByTestId("subtasks-add-save")).toBeDisabled();
  await expect(panel.getByTestId("subtasks-add-title")).toHaveValue("Inline draft");
  await join.click();
  await batch.getByRole("button", { name: "Create" }).click();
  await expect(batch).toHaveCount(0);
  expect(sent).toEqual(["First child", "Second child"]);
});

test("an open move message cannot submit after the viewer leaves", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "drop-membership");
  const visitor = await newAgent(state, "drop-visitor", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Task with a move message", { status: "Backlog" });
  const ref = `${board}#${item.number}`;
  const moves: unknown[] = [];
  await page.addInitScript(() => localStorage.setItem("board.settings", JSON.stringify({ dropMessage: true })));
  await page.route("**/api/v1/rpc", async (route) => {
    const call = route.request().postDataJSON();
    if (call?.method === "move_item") moves.push(call.params);
    await route.continue();
  });
  await openBoard(page, state, board, visitor);
  await dragCard(page, ref, "Queued");
  const dialog = page.getByTestId("drop-message");
  const message = dialog.getByTestId("drop-message-text");
  const submit = dialog.getByTestId("drop-message-move");
  await message.fill("Keep this move message");
  await rpc(state, "leave_board", { board }, visitor);
  await expect(page.locator("main.board")).toHaveAttribute("data-member", "false");
  await expect(submit, "An open move message blocks submission after leaving").toBeDisabled();
  await message.press("ControlOrMeta+Enter");
  await dialog.evaluate((form: HTMLFormElement) => form.requestSubmit());
  await frames(page);
  expect(moves).toEqual([]);
  await dialog.getByRole("button", { name: "Join board" }).click();
  await expect(message).toHaveValue("Keep this move message");
  await submit.click();
  await expect(column(page, "Queued").locator(`article.card[data-ref="${ref}"]`)).toBeVisible();
  expect(moves).toEqual([expect.objectContaining({ message: "Keep this move message" })]);
});

test("files for an in-flight comment wait for rejoin", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "comment-membership");
  const visitor = await newAgent(state, "comment-visitor", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Task with a comment");
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method !== "add_comment") return route.continue();
    const response = await route.fetch();
    await held;
    await route.fulfill({ response });
  });
  const panel = page.getByTestId("item-panel");
  const post = panel.getByTestId("comment-post");
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  let upload!: Promise<boolean>;
  try {
    await openBoard(page, state, board, visitor);
    await card(page, `${board}#${item.number}`).click();
    await panel.getByTestId("comment-text").fill("Comment with a file");
    await panel.getByTestId("comment-attach-input").setInputFiles({
      name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from("Keep this file"),
    });
    await post.click();
    await expect(panel.getByTestId("comment-body")).toHaveText("Comment with a file");
    await rpc(state, "leave_board", { board }, visitor);
    await expect(join).toBeVisible();
    upload = page.waitForRequest(
      (request) => request.method() === "PUT" && request.url().endsWith("/api/v1/attachments"),
      { timeout: 1200 },
    ).then(() => true, (error) => {
      if (error.name !== "TimeoutError") throw error;
      return false;
    });
  } finally {
    release();
  }
  expect(await upload, "The comment sends no file while membership is lost").toBe(false);
  await join.click();
  await expect(panel.getByTestId("attachment-open")).toHaveText("notes.txt");
});

test("a sub-task picker returns focus to the item after membership loss", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "subtask-picker");
  const viewer = await newAgent(state, "subtask-viewer", "human");
  await joinBoard(state, board, viewer);
  const { item: parent } = await createTask(state, board, "Parent");
  await rpc(state, "create_item", { board, kind: "task", title: "Child", parent: parent.id });
  await openBoard(page, state, board, viewer);
  await card(page, `${board}#${parent.number}`).press("Space");
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-layout", "peek");
  await panel.getByTestId("subtask-priority").click();
  const menu = page.getByTestId("priority-menu");
  await expect(menu).toBeVisible();
  await expect(menu.locator(":focus")).toHaveCount(1);

  await rpc(state, "leave_board", { board }, viewer);
  await expect(panel.getByTestId("item-join")).toBeVisible();
  await expect(menu).toHaveCount(0);
  await expect(panel.getByTestId("subtasks-toggle"), "Focus returns from the sub-task picker to the item").toBeFocused();
  await expect(panel.getByTestId("subscriber-picker")).toHaveCount(0);
  await panel.getByTestId("item-join").getByRole("button", { name: "Join board" }).click();
  await panel.getByTestId("subscriber-picker").click();
  const subscribers = page.getByTestId("subscriber-menu");
  await expect(subscribers).toBeVisible();
  await rpc(state, "leave_board", { board }, viewer);
  await expect(panel.getByTestId("item-join")).toBeVisible();
  await expect(subscribers).toHaveCount(0);
  await expect(panel).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
});

test("a membership refusal keeps comment files and their upload keys", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "attachment-refusal");
  const viewer = await newAgent(state, "attachment-viewer", "human");
  await joinBoard(state, board, viewer);
  const { item } = await createTask(state, board, "Task with files");
  const uploads: { name: string; key: string }[] = [];
  await page.route("**/api/v1/attachments", async (route) => {
    if (route.request().method() !== "PUT") return route.continue();
    const headers = route.request().headers();
    uploads.push({ name: headers["x-board-attachment-name"], key: headers["x-board-idempotency-key"] });
    if (uploads.length !== 1) return route.continue();
    // The daemon's refusal can arrive before the membership event.
    await route.fulfill({ status: 409, json: {
      ok: false,
      error: { code: "conflict", message: "Join the board", retryable: false, details: { reason: "not_a_member" } },
    } });
  });
  await openBoard(page, state, board, viewer);
  await card(page, `${board}#${item.number}`).click();
  const panel = page.getByTestId("item-panel");
  await panel.getByTestId("comment-text").fill("Comment with two files");
  await panel.getByTestId("comment-attach-input").setInputFiles(["first.txt", "second.txt"].map((name) => ({
    name, mimeType: "text/plain", buffer: Buffer.from(name),
  })));
  await panel.getByTestId("comment-post").click();
  const join = panel.getByTestId("item-join").getByRole("button", { name: "Join board" });
  await expect(join, "An upload membership refusal stops the queue and offers to join").toBeVisible();
  expect(uploads.map(({ name }) => name)).toEqual(["first.txt"]);
  await join.click();
  await expect(panel.getByTestId("attachment-open")).toHaveText(["first.txt", "second.txt"]);
  expect(uploads.map(({ name }) => name)).toEqual(["first.txt", "first.txt", "second.txt"]);
  expect(uploads[0].key).toBeTruthy();
  expect(uploads[1].key).toBe(uploads[0].key);
});

test("label creation stays disabled when a write is held and membership ends", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "queued-membership");
  const visitor = await newAgent(state, "label-visitor", "human");
  await joinBoard(state, board, visitor);
  const { label } = await rpc(state, "create_label", { board, name: "bug" });
  const { item } = await createTask(state, board, "Label this task");
  const ref = `${board}#${item.number}`;
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  const writes: string[] = [];
  await page.route("**/api/v1/rpc", async (route) => {
    const request = route.request().postDataJSON();
    if (request?.method === "create_label" || (request?.method === "update_item" && request.params?.create_missing)) writes.push(request.method);
    if (request?.method !== "update_item" || !request.params?.add_labels?.includes(label.id)) return route.continue();
    const response = await route.fetch();
    await held;
    await route.fulfill({ response });
  });
  try {
    await openBoard(page, state, board, visitor);
    await card(page, ref).click();
    const panel = page.getByTestId("item-panel");
    await panel.getByTestId("labels-edit").click();
    const menu = page.getByTestId("labels-menu");
    await menu.getByRole("searchbox").fill("bu");
    await menu.getByTestId("label-option").filter({ hasText: "bug" }).click();
    await expect.poll(async () => (await getItem(state, ref)).item.labels).toEqual([label.id]);
    const create = menu.getByRole("menuitem", { name: "Create label “bu”" });
    await expect(create).toBeDisabled();
    await create.dispatchEvent("click");
    await rpc(state, "leave_board", { board }, visitor);
    await expect(panel.getByTestId("item-join")).toBeVisible();
  } finally {
    release();
  }
  await expect(page.getByTestId("labels-menu")).toHaveCount(0);
  expect(writes, "Label creation sends no write after leaving").toHaveLength(0);
});

test("a pending owner confirmation does not open after the viewer leaves the board", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "owner-membership");
  const visitor = await newAgent(state, "owner-visitor", "human");
  await joinBoard(state, board, visitor);
  const { item } = await createTask(state, board, "Owned task", { owner: state.agent.id });
  const chunk = /\/ConfirmDialog-[\w-]+\.js$/;
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route(chunk, async (route) => {
    await held;
    await route.continue();
  }, { times: 1 });
  const panel = page.getByTestId("item-panel");
  const requested = page.waitForRequest(chunk);
  try {
    await openBoard(page, state, board, visitor);
    await card(page, `${board}#${item.number}`).click();
    await panel.getByTestId("owner-picker").click();
    await page.getByTestId("owner-me").click();
    await requested;
    await rpc(state, "leave_board", { board }, visitor);
    await expect(panel.getByTestId("item-join")).toBeVisible();
    await expect(panel.getByTestId("item-board")).not.toHaveAttribute("aria-haspopup", "dialog");
    await panel.getByTestId("item-actions").press("Enter");
    const menu = page.getByTestId("item-actions-menu");
    await expect(menu.getByRole("menuitem")).toHaveText([/Copy ID/, /Copy branch name/, /Copy link/]);
  } finally {
    release();
  }
  const response = await (await requested).response();
  expect(response?.ok()).toBe(true);
  await response?.finished();
  const opened = await page.getByTestId("steal-confirm").waitFor({ state: "attached", timeout: 1000 })
    .then(() => true, (error) => {
      if (error.name !== "TimeoutError") throw error;
      return false;
    });
  expect(opened, "The owner confirmation stays closed after leaving").toBe(false);
});

test("a board that requires an administrator grant does not offer self-join", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "grant");
  const visitor = await newAgent(state, "grant-visitor", "human");
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as { manifest: { features: string[] } };
    welcome.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json: welcome });
  });
  await openBoard(page, state, board, visitor);

  const prompt = page.locator('[data-testid="join-prompt"]');
  await expect(prompt).toContainText("Ask a board administrator for access.");
  await expect(prompt.locator('[data-testid="join-board"]')).toHaveCount(0);
});

test("hosted search reads and writes its field in memory", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "legacy-search");
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}?q=Old+task+title`);
  const search = page.getByTestId("board-search");
  await expect(search).toHaveValue("");
  await page.waitForURL(boardUrl(state, board));
  await search.fill("Typed task title");
  await expect(search).toHaveValue("Typed task title");
  await expect(page).toHaveURL(boardUrl(state, board));
});

test("an overflow re-list and a delayed first inbox cursor clear boards and reload both tabs", async ({ page, browser }) => {
  const state = readState();
  const former = await createBoard(state, "former-board");
  const other = await createBoard(state, "open-board");
  const visitor = await newAgent(state, "shared-visitor", "human");
  for (const board of [former, other]) await joinBoard(state, board, visitor);
  await admin(state, "set_member_role", { board: former, agent: visitor.agent.id, role: "admin" });
  const second = await browser.newContext();
  const otherTab = await second.newPage();
  let endAccess!: () => void;
  const ended = new Promise<void>((resolve) => { endAccess = resolve; });
  let releaseCursor!: () => void;
  const cursorGate = new Promise<void>((resolve) => { releaseCursor = resolve; });
  let cursorRequested = false;
  let firstLoadFailed = false;
  let cursorReleased = false;
  let inboxReads = 0;
  let deleted = false;
  let closing = false;
  const counters = [0, 0];
  const started = [false, false];
  const resumed = [false, false];
  try {
    for (const [index, tab] of [page, otherTab].entries()) {
      let head: string;
      let signal: string;
      await authorize(tab, state, visitor);
      await tab.addInitScript(() => { Math.random = () => 0.9; });
      await tab.route("**/api/v1/hello", async (route) => {
        const response = await route.fetch();
        const json = await response.json();
        json.manifest.features.push("board.join_requires_grant");
        json.manifest.events.push("board_access_ended");
        await route.fulfill({ response, json });
      });
      // Model the hosted private stream and its snapshot cursor.
      await tab.route("**/api/v1/inbox/events*", async (route) => {
        started[index] = true;
        await ended;
        if (closing) return;
        const after = route.request().headers()["last-event-id"];
        if (after === signal && counters[index] === 2) resumed[index] = true;
        const [store, seq] = head?.split(".") ?? [];
        const overflow = { cursor: `${store}.${Number(seq) + 1}.00000001`, seq: Number(seq) + 1,
          at: 1, kind: "message_received",
          data: { message: { id: uniqueSlug("digest"), created_at: 1, topic: "overflow" } } };
        const body = index === 0 && after === head
          ? `id: ${overflow.cursor}\nevent: message_received\ndata: ${JSON.stringify(overflow)}\n\n` : ": ready\n\n";
        await route.fulfill({ contentType: "text/event-stream", body });
      });
      await tab.route("**/api/v1/rpc", async (route) => {
        const { method, params } = route.request().postDataJSON();
        if (method === "inbox_after") {
          await ended;
          return route.fulfill({ json: { ok: true, result: { events: [], cursor: params.after } } });
        }
        if (method !== "list_inbox" || !params.unread_only) return route.fallback();
        if (index === 1) inboxReads++;
        if (index === 1 && !cursorReleased) {
          if (!firstLoadFailed) {
            firstLoadFailed = true;
            return route.fulfill({ status: 503, json: { ok: false, error: { code: "unavailable", message: "Try again" } } });
          }
          cursorRequested = true;
          await cursorGate;
          if (closing) return;
        }
        const response = await route.fetch();
        const json = await response.json();
        if (deleted && signal) json.result.cursor = signal;
        else {
          head = json.result.cursor;
          const [store, seq] = head.split(".");
          signal = deleted ? head : `${store}.${Number(seq) + 2}.00000001`;
        }
        await route.fulfill({ response, json });
      });
    }
    await page.goto(boardUrl(state, other));
    await otherTab.goto(`${state.httpUrl}/#/`);
    const picker = (board: string) => otherTab.locator(`.picker [data-slug="${board}"]`);
    const formerRail = (tab: Page) => tab.locator(`[data-testid="nav-board"][data-slug="${former}"]`);
    await expect(picker(other)).toBeVisible();
    await expect(picker(former)).toBeVisible();
    await expect(formerRail(page)).toBeVisible();
    await expect.poll(() => started[0]).toBe(true);
    await otherTab.getByTestId("inbox-toggle").click();
    const panel = otherTab.getByTestId("inbox-panel");
    await expect(panel.getByTestId("inbox-empty")).toHaveText("Messages could not be loaded.");
    const reads = inboxReads;
    await panel.getByRole("button", { name: "Retry" }).click();
    await expect.poll(() => inboxReads).toBeGreaterThan(reads);
    await expect.poll(() => cursorRequested).toBe(true);
    expect(started[1]).toBe(false);
    for (const [index, tab] of [page, otherTab].entries()) {
      tab.on("request", (request) => {
        if (request.isNavigationRequest() && request.frame() === tab.mainFrame()) counters[index]++;
      });
    }
    await rpc(state, "delete_board", { board: former }, visitor);
    deleted = true;
    const reloaded = Promise.all([page.waitForEvent("load"), otherTab.waitForEvent("load")]);
    cursorReleased = true;
    releaseCursor();
    endAccess();
    await expect(page.getByRole("alert")).toBeVisible();
    await expect(otherTab.getByRole("alert")).toBeVisible();
    await expect(page.getByTestId("left-nav")).toHaveCount(0);
    await expect(picker(other)).toHaveCount(0);
    await expect(picker(former)).toHaveCount(0);
    expect(counters[1]).toBe(0);
    await expect.poll(() => counters).toEqual([1, 1]);
    await reloaded;
    for (const tab of [page, otherTab]) {
      await expect(tab.getByRole("alert")).toHaveText("A board is no longer available to you. Reload the page to continue.");
      await expect(tab.getByTestId("left-nav")).toHaveCount(0);
    }
    await Promise.all([page.reload(), otherTab.reload()]);
    await expect(page.locator(`[data-testid="nav-board"][data-slug="${other}"]`)).toBeVisible();
    await expect(formerRail(page)).toHaveCount(0);
    await expect(picker(other)).toBeVisible();
    await expect(picker(former)).toHaveCount(0);
    await expect.poll(() => resumed.every(Boolean)).toBe(true);
    expect(counters).toEqual([2, 2]);
  } finally {
    closing = true;
    endAccess();
    releaseCursor();
    await quietRoutes(second);
    await second.close();
  }
});

test("a hosted board access event clears private content before the scheduled reload", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "access-event");
  const { item } = await createTask(state, board, "Private task");
  await authorize(page, state);
  await page.clock.install();
  await page.addInitScript(() => { Math.random = () => 0.9; });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    json.manifest.events.push("board_access_ended");
    await route.fulfill({ response, json });
  });
  let publish!: () => void;
  const ready = new Promise<void>((resolve) => { publish = resolve; });
  let subscribed = false;
  await page.route("**/api/v1/inbox/events*", async (route) => {
    const [store, seq] = route.request().headers()["last-event-id"].split(".");
    subscribed = true;
    await ready;
    const event = {
      cursor: `${store}.${Number(seq) + 1}.00000001`, seq: Number(seq) + 1, at: 1,
      kind: "board_access_ended", data: {},
    };
    await route.fulfill({
      contentType: "text/event-stream",
      body: `id: ${event.cursor}\nevent: ${event.kind}\ndata: ${JSON.stringify(event)}\n\n`,
    });
  });
  try {
    await page.goto(boardUrl(state, board));
    const task = card(page, `${board}#${item.number}`);
    await expect(task).toBeVisible();
    await expect.poll(() => subscribed).toBe(true);
    await page.clock.pauseAt(await page.evaluate(() => Date.now() + 100));
    let navigations = 0;
    page.on("request", (request) => {
      if (request.isNavigationRequest() && request.frame() === page.mainFrame()) navigations++;
    });
    publish();
    const notice = page.getByRole("alert");
    await expect(notice).toHaveText("A board is no longer available to you. Reload the page to continue.");
    await expect(task).toHaveCount(0);
    await expect(page.getByTestId("left-nav")).toHaveCount(0);
    expect(navigations).toBe(0);
    const reload = page.waitForEvent("load");
    await page.clock.runFor(3_000);
    await reload;
    await expect(notice).toBeVisible();
    expect(navigations).toBe(1);
  } finally {
    publish();
  }
});

test("another person's member removal reloads the page and removes the board from the rail and picker", async ({ page }) => {
  const state = readState();
  const name = "Board with a grant";
  const former = await createBoard(state, "removed-grant", { name });
  const other = await createBoard(state, "retained-grant");
  const viewer = await newAgent(state, "removed-viewer", "human");
  for (const board of [former, other]) await joinBoard(state, board, viewer);
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    json.manifest.events.push("board_access_ended");
    await route.fulfill({ response, json });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const request = route.request().postDataJSON();
    if (request.method !== "list_boards") return route.fallback();
    request.params.member = true;
    await route.fulfill({ response: await route.fetch({ postData: request }) });
  });
  await authorize(page, state, viewer);
  await page.goto(`${state.httpUrl}/#/`);
  const rail = page.getByTestId("left-nav");
  const picker = page.locator(".picker");
  await expect(rail.getByText(name, { exact: true })).toBeVisible();
  await expect(picker.getByText(name, { exact: true })).toBeVisible();
  await expect(page.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live");

  const reload = page.waitForEvent("load");
  await rpc(state, "remove_member", { board: former, agent: viewer.agent.id });
  const inbox = await rpc(state, "list_inbox", { unread_only: true }, viewer);
  expect(inbox.items.map((message: { topic?: string }) => message.topic)).toContain("member_removed");
  await reload;
  await expect(page.getByRole("alert")).toHaveText("A board is no longer available to you. Reload the page to continue.");
  await page.reload();
  await expect(rail.locator(`[data-slug="${other}"]`).first()).toBeVisible();
  await expect(picker.locator(`[data-slug="${other}"]`)).toBeVisible();
  await expect(rail.getByText(name, { exact: true })).toHaveCount(0);
  await expect(picker.getByText(name, { exact: true })).toHaveCount(0);
});

test("a repeated hosted inbox reset shows the notice and limits reloads", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "inbox-reset");
  await authorize(page, state);
  await page.clock.install();
  await page.addInitScript(() => { Math.random = () => 0.25; });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    json.manifest.events.push("board_access_ended");
    await route.fulfill({ response, json });
  });
  let sendReset!: () => void;
  const reset = new Promise<void>((resolve) => { sendReset = resolve; });
  let streams = 0;
  await page.route("**/api/v1/inbox/events*", async (route) => {
    streams++;
    await reset;
    await route.fulfill({ contentType: "text/event-stream", body: 'event: reset\ndata: {"reason":"snapshot_required"}\n\n' });
  });
  try {
    await page.goto(boardUrl(state, board));
    await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
    await expect.poll(() => streams).toBe(1);
    let navigations = 0;
    page.on("request", (request) => {
      if (request.isNavigationRequest() && request.frame() === page.mainFrame()) navigations++;
    });
    const reloaded = page.waitForEvent("load");
    sendReset();
    await expect.poll(() => navigations).toBe(1);
    await reloaded;
    const notice = page.getByRole("alert");
    await expect(notice).toHaveText("A board is no longer available to you. Reload the page to continue.");
    expect(streams).toBe(1);
    await page.reload();
    await expect.poll(() => streams).toBe(2);
    await expect(notice).toBeVisible();
    await page.clock.runFor(3_001);
    expect(navigations).toBe(2);
  } finally {
    sendReset();
  }
});

test("an access-end reload keeps the history positions and shows the notice", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "access-end");
  const title = "Text from the open task";
  const { item } = await createTask(state, board, title);
  const visitor = await newAgent(state, "access-end-visitor", "human");
  await joinBoard(state, board, visitor);
  let access = "open";
  let releaseHello!: () => void;
  const hello = new Promise<void>((resolve) => { releaseHello = resolve; });
  await page.route("**/api/v1/hello", async (route) => {
    if (access === "ended") await hello;
    const response = await route.fetch();
    const welcome = (await response.json()) as { manifest: { features: string[] } };
    welcome.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json: welcome });
  });
  const stream = await holdBoardStream(page);
  await page.route("**/api/v1/rpc", async (route) => {
    if (access === "open" || route.request().postDataJSON()?.method !== "get_board_view") return route.fallback();
    if (access === "offline") return route.abort();
    await route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board not found" } } });
  });
  await authorize(page, state, visitor);
  await page.goto(boardUrl(state, board));
  const search = page.getByTestId("board-search");
  await search.fill(title);
  await expect(search).toHaveValue(title);
  await card(page, `${board}#${item.number}`).locator(".card-title").click();
  const panel = page.getByTestId("item-panel");
  const draft = panel.getByTestId("comment-text");
  await expect(panel.getByTestId("item-title")).toHaveText(title);
  await draft.click();
  await draft.pressSequentially("A draft that quotes the open task");
  await pickItemAction(page, "action-links");
  const linkForm = panel.getByTestId("link-form");
  const linkTarget = linkForm.getByTestId("link-target");
  const draftLink = "https://example.com/draft-link";
  await linkTarget.fill(draftLink);
  await panel.getByTestId("item-priority").click();
  const priorityMenu = page.getByTestId("priority-menu");
  await expect(priorityMenu).toBeVisible();
  const taskUrl = `${boardUrl(state, board)}/i/${item.number}`;
  const taskEntry: number = await page.evaluate(() => history.state.i);
  const atEntry = (i: number) => expect.poll(() => page.evaluate(() => history.state.i)).toBe(i);
  let reloads = 0;
  page.on("request", (request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) reloads++;
  });

  access = "offline";
  stream.end();
  await expect(page.getByTestId("out-of-sync")).toBeAttached();
  await expect(draft).toHaveText("A draft that quotes the open task");
  await expect(linkTarget).toHaveValue(draftLink);
  await expect(priorityMenu).toBeVisible();
  expect(reloads).toBe(0);

  await rpc(state, "leave_board", { board }, visitor);
  access = "ended";
  await expect.poll(() => reloads, { timeout: 10_000 }).toBe(1);
  await expect(page.getByTestId("connecting")).toBeVisible();
  await expect(page.getByText(title, { exact: true })).toHaveCount(0);
  await expect(linkForm).toHaveCount(0);
  await expect(priorityMenu).toHaveCount(0);
  await expect(page).toHaveURL(taskUrl);
  await atEntry(taskEntry);
  await page.goBack();
  await expect(page).toHaveURL(boardUrl(state, board));
  await atEntry(taskEntry - 1);
  await expect(page.getByTestId("connecting")).toBeVisible();
  releaseHello();
  const notice = page.getByRole("alert");
  await expect(notice).toHaveText("A board is no longer available to you. Reload the page to continue.");
  await expect(notice).toBeVisible();
  await expect(page).toHaveURL(boardUrl(state, board));
  await atEntry(taskEntry - 1);
  await expect(page.locator("main.board")).toHaveCount(0);
  await expect(page.getByText(title, { exact: true })).toHaveCount(0);
  await expect(draft).toHaveCount(0);
  await page.goForward();
  await expect(page).toHaveURL(taskUrl);
  await atEntry(taskEntry);
  await expect(notice).toBeVisible();
  await expect(linkForm).toHaveCount(0);
  await expect(priorityMenu).toHaveCount(0);
  expect(reloads).toBe(1);
});

test("a not_a_member refusal puts the card back and shows the join prompt", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "left");
  const created = await createTask(state, board, "Refused for non-members", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  const visitor = await newAgent(state, "leaver", "human");
  await joinBoard(state, board, visitor);
  // No live stream: the UI cannot hear about the leave below until it moves.
  await blockLiveUpdates(page);
  await authorize(page, state, visitor);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"][data-member="true"]')).toBeVisible();
  await rpc(state, "leave_board", { board }, visitor);

  await dragCard(page, reference, "Queued");
  await expect(page.locator('[data-testid="join-prompt"]')).toBeVisible();
  await expect(page.locator('[data-testid="toast"]')).toContainText("Join this board");
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  expect((await getItem(state, reference)).item.version).toBe(created.item.version);
});

test("board roles: a member sees no instructions editor, and a drag the owner policy refuses rolls back with the reason", async ({ page }) => {
  const state = readState();
  // The creator (the e2e human) is the board's admin.
  const board = await createBoard(state, "roles", { instructions: "Admins write the process." });
  const owned = await createTask(state, board, "Owned by the builder", { status: "Backlog", owner: SEED.builder });
  const unowned = await createTask(state, board, "Owned by nobody", { status: "Backlog" });
  const ownedRef = `${board}#${owned.item.number}`;
  const unownedRef = `${board}#${unowned.item.number}`;
  await rpc(state, "update_board", { board, move_policy: "owner" });
  const viewer = await newAgent(state, "roles-member", "human");
  await joinBoard(state, board, viewer);
  await openBoard(page, state, board, viewer);
  const main = page.locator("main.board");
  await expect(main).toHaveAttribute("data-member", "true");
  await expect(main).toHaveAttribute("data-admin", "false");
  await expect(main).toHaveAttribute("data-move-policy", "owner");

  // Members read the instructions but get no editor.
  await page.locator('[data-testid="instructions-toggle"]').click();
  const panel = page.locator('[data-testid="instructions-panel"]');
  await expect(panel.locator('[data-testid="instructions-text"]')).toHaveText("Admins write the process.");
  await expect(panel.locator('[data-testid="instructions-edit"]')).toHaveCount(0);
  await expect(panel.locator('[data-testid="viewer-role"]')).toHaveCount(0);
  await page.locator('[aria-label="Close instructions"]').click();

  // A pointer drag of someone else's card: refused, back in place, explained.
  await expect(card(page, ownedRef)).toHaveAttribute("data-locked", "true");
  await dragCard(page, ownedRef, "Queued");
  await expect(page.locator('[data-testid="toast"]')).toHaveText(`Only @${SEED.builder} or a board admin can move ${ownedRef}.`);
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${ownedRef}"]`)).toBeVisible();
  await expect(card(page, ownedRef)).not.toHaveClass(/pending/);
  expect((await getItem(state, ownedRef)).item.version).toBe(owned.item.version);

  // A keyboard drag of an unowned card: the same rollback, worded for no owner.
  const unownedCard = card(page, unownedRef);
  await waitForDrag(unownedCard);
  await unownedCard.focus();
  await page.keyboard.press("Shift+Space");
  await expect(unownedCard).toHaveClass(/lifted/);
  await page.keyboard.press("ArrowRight");
  await expect(column(page, "Queued").locator(".drop-line")).toHaveCount(1);
  await page.keyboard.press("Space");
  await expect(page.locator('[data-testid="toast"]')).toHaveText("Only a board admin can move unowned cards on this board.");
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${unownedRef}"]`)).toBeVisible();
  expect((await getItem(state, unownedRef)).item.version).toBe(unowned.item.version);

  // Promoted live (member_role_changed): the editor appears, the cards unlock.
  await rpc(state, "set_member_role", { board, agent: viewer.agent.name, role: "admin" });
  await expect(main).toHaveAttribute("data-admin", "true");
  await expect(card(page, ownedRef)).not.toHaveAttribute("data-locked", "true");
  await page.locator('[data-testid="instructions-toggle"]').click();
  await expect(panel.locator('[data-testid="instructions-edit"]')).toBeVisible();
  await expect(panel.locator('[data-testid="viewer-role"]')).toHaveText("admin");
});

test("create: a task from the board view lands in its column and opens; a project from the projects view", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "create-ui");
  let releaseForm!: () => void;
  const held = new Promise<void>((resolve) => { releaseForm = resolve; });
  await page.route(/\/assets\/CreateItemForm-[^/]+\.js$/, async (route) => {
    await held;
    await route.continue();
  });
  await openBoard(page, state, board);
  const dialog = page.locator('[data-testid="create-item"]');
  const panel = page.locator('[data-testid="item-panel"]');

  // The first shortcut opens the form even while its code is pending.
  await page.locator("main.board").click({ position: { x: 5, y: 5 } });
  try {
    await page.keyboard.press("c");
    await expect(page.getByTestId("lazy-loading")).toContainText("the form");
    await page.getByTestId("new-item").click();
  } finally {
    releaseForm();
  }
  await expect(dialog).toBeVisible();
  await expect(dialog.locator('[data-testid="create-title"]')).toBeFocused();
  await dialog.locator('[data-testid="create-title"]').fill("Write the brief");
  await dialog.locator('[data-testid="create-description"]').fill("Outline **first**.");
  await dialog.locator('[data-testid="create-submit"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("Write the brief");
  await expect(column(page, "Queued").locator("article.card", { hasText: "Write the brief" })).toHaveCount(1);
  await expect(column(page, "Queued").locator(".column-total")).toHaveAttribute("data-total", "1");
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);

  // A column's "+" presets its status; Ctrl+Enter creates.
  await column(page, "In Progress").locator('[data-testid="column-new"]').click();
  await dialog.locator('[data-testid="create-title"]').fill("Start the work");
  await dialog.locator('[data-testid="create-title"]').press("Control+Enter");
  await expect(column(page, "In Progress").locator("article.card", { hasText: "Start the work" })).toHaveCount(1);
  // The new task's page is open (its keys registered) before Escape closes it.
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("Start the work");
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);

  // `c` opens the form outside fields; Escape closes it.
  await page.locator("main.board").click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("c");
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  const created = await rpc(state, "list_items", { board, kind: "task" });
  expect(created.items.map((item: { title: string }) => item.title).sort()).toEqual(["Start the work", "Write the brief"]);

  // "New project" in the projects view.
  await openBoard(page, state, board, undefined, "project");
  await page.locator('[data-testid="new-item"]').click();
  await expect(dialog).toHaveAttribute("data-kind", "project");
  await dialog.locator('[data-testid="create-title"]').fill("Launch plan");
  await dialog.locator('[data-testid="create-submit"]').click();
  await expect(column(page, "Planned").locator('article.card[data-kind="project"]', { hasText: "Launch plan" })).toHaveCount(1);
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("Launch plan");
});

test("unified: every board's tasks by category, the Board filter, and drags across categories", async ({ page }) => {
  const state = readState();
  const alpha = await createBoard(state, "unified-a");
  const beta = uniqueSlug("unified-b");
  const betaNameQuery = `release ${beta.slice(-10)}`;
  const betaName = `Beta ${betaNameQuery} coordination and planning for shared services`;
  // Board beta has no Review status, and calls its queued status "Todo".
  await rpc(state, "create_board", {
    slug: beta,
    name: betaName,
    task_statuses: [
      { name: "Todo", category: "queued" },
      { name: "Doing", category: "active" },
      { name: "Shipped", category: "done" },
    ],
  });
  const a = await createTask(state, alpha, "Alpha work", { status: "Queued" });
  const b = await createTask(state, beta, "Beta work", { status: "Todo" });
  const aRef = `${alpha}#${a.item.number}`;
  const bRef = `${beta}#${b.item.number}`;
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/`);
  await page.locator('[data-testid="unified-entry"]').click();
  const unified = page.locator('[data-testid="unified"]');
  await expect(unified).toBeVisible();
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  const findPr = page.getByTestId("left-nav").getByTestId("find-pr-toggle");
  await findPr.click();
  await expect(page.getByTestId("find-pr-input")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("find-pr")).toHaveCount(0);
  // Other tests' boards are here too: the Board filter (a menu of checkbox items) keeps this test's two.
  const filter = page.locator('[data-testid="board-filter"]');
  const toggle = filter.locator('[data-testid="board-filter-toggle"]');
  // The menu is the shared Menu primitive, in a popover layer (a portal outside the toolbar).
  const menu = page.locator('[data-testid="board-filter-menu"] [role="menu"]');
  const item = (slug: string) => menu.locator(`[role="menuitemcheckbox"][data-board="${slug}"]`);
  const all = menu.getByRole("menuitemcheckbox", { name: "All boards" });
  await toggle.click();
  await expect(menu).toBeVisible();
  await expect(all).toBeChecked();
  const betaLabel = item(beta).locator(".ui-menu-label");
  const betaHint = item(beta).locator(".ui-menu-count");
  await expect(betaLabel).toHaveText(betaName);
  await expect.poll(() => betaLabel.evaluate((el) => el.scrollWidth > el.clientWidth)).toBe(true);
  await expect(betaHint).toContainText(beta);
  await expect(betaHint).toHaveCSS("font-family", /monospace/);
  await expect(item(beta)).toHaveAttribute("title", `${betaName} (${beta})`);
  await item(alpha).click();
  await expect(all).not.toBeChecked();
  await all.click();
  await expect(all).toBeChecked();
  await expect(toggle).toContainText("Boards All");
  await expect(item(alpha)).not.toBeChecked();
  await item(alpha).click();
  await expect(item(alpha)).toHaveAttribute("aria-checked", "true");
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(toggle).toBeFocused();
  // The keyboard: Down on the trigger opens the menu on its first row, and Down moves on.
  const rows = menu.locator('[role="menuitemcheckbox"]');
  await page.keyboard.press("ArrowDown");
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  await expect(rows.first()).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await expect(rows.nth(1)).toBeFocused();
  await page.keyboard.type(betaNameQuery);
  await expect(rows).toHaveCount(1);
  await expect(item(beta)).toBeFocused();
  await page.keyboard.press("Escape");
  // Typing filters the rows (type-to-filter): beta's slug leaves its row, which takes focus;
  // Enter toggles it (Space would type a space into the filter) and the menu stays open.
  await page.keyboard.type(beta);
  await expect(rows).toHaveCount(1);
  await expect(item(beta)).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(item(beta)).toHaveAttribute("aria-checked", "true");
  // The first Esc clears the filter, the second closes the menu, back to the trigger.
  await page.keyboard.press("Escape");
  await expect(rows.nth(1)).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(toggle).toBeFocused();
  await expect(toggle).toHaveAttribute("aria-expanded", "false");
  const queued = column(page, "Queued");
  // Both boards' cards, each with its board chip; beta's shows its own status name.
  await expect(queued.locator(`article.card[data-ref="${aRef}"] [data-testid="board-chip"]`)).toHaveText(alpha);
  await expect(queued.locator(`article.card[data-ref="${bRef}"] [data-testid="status-note"]`)).toHaveText("Todo");
  await expect(queued.locator(`article.card[data-ref="${aRef}"] [data-testid="status-note"]`)).toHaveCount(0);

  // The Board filter narrows the view further, and is remembered.
  await toggle.click();
  await item(beta).click();
  await expect(item(beta)).toHaveAttribute("aria-checked", "false");
  await toggle.click();
  await expect(queued.locator(`article.card[data-ref="${bRef}"]`)).toHaveCount(0);
  await expect(queued.locator(`article.card[data-ref="${aRef}"]`)).toHaveCount(1);
  await page.reload();
  await expect(column(page, "Queued").locator(`article.card[data-ref="${aRef}"]`)).toHaveCount(1);
  await expect(column(page, "Queued").locator(`article.card[data-ref="${bRef}"]`)).toHaveCount(0);
  await toggle.click();
  await item(beta).click();
  await toggle.click();
  await expect(column(page, "Queued").locator(`article.card[data-ref="${bRef}"]`)).toHaveCount(1);
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });

  // A drag to Active moves the card to its board's first active status.
  await dragCard(page, aRef, "Active");
  await expect(column(page, "Active").locator(`article.card[data-ref="${aRef}"]`)).toHaveCount(1);
  const alphaView = await rpc(state, "get_board_view", { board: alpha, kind: "task" });
  const inProgress = alphaView.columns.find((c: { status: { name: string } }) => c.status.name === "In Progress").status.id;
  await expect.poll(async () => (await getItem(state, aRef)).item.status_id).toBe(inProgress);
  // Beta has no Review status: the drop is refused, and the card stays.
  await dragCard(page, bRef, "Review");
  await expect(page.locator('[data-testid="toast"]')).toContainText(`Board ${beta} has no Review status.`);
  await expect(column(page, "Queued").locator(`article.card[data-ref="${bRef}"]`)).toHaveCount(1);

  // Opening a card shows its item panel over the unified view; closing it returns there.
  await column(page, "Queued").locator(`article.card[data-ref="${bRef}"]`).click();
  await expect(page.locator('[data-testid="item-panel"] [data-testid="item-title"]')).toHaveText("Beta work");
  await expect(page).toHaveURL(new RegExp(`#/unified/b/${beta}/i/${b.item.number}$`));
  await page.keyboard.press("Escape");
  await expect(page.locator('[data-testid="item-panel"]')).toHaveCount(0);
  await expect(page).toHaveURL(/#\/unified$/);
});

test("unified: the daemon's cross-board order, past each board's first page", async ({ page }) => {
  const state = readState();
  const alpha = await createBoard(state, "order-a");
  const beta = await createBoard(state, "order-b");
  // Alpha's first 50 queued cards (its own first page) are all priority none;
  // its urgent card is the 51st by rank, so only the daemon's order puts it first.
  const fillers = [];
  for (let n = 0; n < 50; n += 1) fillers.push(await createTask(state, alpha, `Filler ${n}`, { status: "Queued" }));
  const urgent = await createTask(state, alpha, "Urgent past the page", { status: "Queued", priority: "urgent" });
  const high = await createTask(state, beta, "Beta high", { status: "Queued", priority: "high" });
  const urgentRef = `${alpha}#${urgent.item.number}`;
  const highRef = `${beta}#${high.item.number}`;
  const firstFiller = `${alpha}#${fillers[0].item.number}`;
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/unified`);
  await expect(page.locator('[data-testid="unified"]')).toBeVisible();
  const filter = page.locator('[data-testid="board-filter"]');
  const toggle = filter.locator('[data-testid="board-filter-toggle"]');
  const menu = page.locator('[data-testid="board-filter-menu"] [role="menu"]');
  await toggle.click();
  for (const slug of [alpha, beta]) await menu.locator(`[role="menuitemcheckbox"][data-board="${slug}"]`).click();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  const queued = column(page, "Queued");
  const refs = () => queued.locator("article.card").evaluateAll((nodes) => nodes.slice(0, 3).map((node) => node.getAttribute("data-ref")));
  // Urgent (alpha, past its first page), then high (beta), then alpha's first none.
  await expect.poll(refs).toEqual([urgentRef, highRef, firstFiller]);
  await expect(queued.locator(".column-total")).toHaveAttribute("data-total", "52");
  await expect(queued.locator('[data-testid="column-partial"]')).toHaveCount(0);
  // A live change reorders: alpha's last filler becomes urgent, and ranks before its urgent card.
  const lastFiller = `${alpha}#${fillers[49].item.number}`;
  await rpc(state, "update_item", { item: lastFiller, priority: "urgent" });
  await expect.poll(refs).toEqual([lastFiller, urgentRef, highRef]);
  // Alpha's urgent card drops to none: it sorts after every filler, past the pages loaded so far.
  await rpc(state, "update_item", { item: urgentRef, priority: "none" });
  await expect.poll(refs).toEqual([lastFiller, highRef, firstFiller]);
});

test("omni-search: filter in place, quick open with a typo, and a task not loaded yet", async ({ page }) => {
  const state = readState();
  const slug = await createBoard(state, "omni");
  const login = await createTask(state, slug, "Fix login bug", { status: "Queued" });
  await createTask(state, slug, "Refactor deploy pipeline", { status: "Queued" });
  // Backlog holds more than its first page: the 53rd task is not loaded at first.
  for (let n = 0; n < 52; n += 1) await createTask(state, slug, `Filler ${n}`);
  const rare = await createTask(state, slug, "Unloaded rare needle");
  const loginRef = `${slug}#${login.item.number}`;
  const rareRef = `${slug}#${rare.item.number}`;
  await openBoard(page, state, slug);
  await expect(card(page, loginRef)).toHaveCount(1);
  await expect(card(page, rareRef)).toHaveCount(0);

  // `/` focuses the search; typing filters the board in place and keeps the text in the address.
  const search = page.getByTestId("board-search");
  await page.locator("main.board").click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("/");
  await expect(search).toBeFocused();
  await search.fill("login");
  await expect(page.locator("article.card")).toHaveCount(1);
  await expect(card(page, loginRef)).toHaveCount(1);
  await expect(page).toHaveURL(/\?q=login$/);
  // Esc clears the query first.
  await search.press("Escape");
  await expect(search).toHaveValue("");
  await expect(page).not.toHaveURL(/\?q=/);
  // The in-place filter pages the column until the unloaded match shows.
  await search.fill("rare needle");
  await expect(card(page, rareRef)).toHaveCount(1, { timeout: 10_000 });
  await search.press("Escape");

  // ⌘K / Ctrl+K opens quick open: a typo still finds the loaded card, highlighted, and Enter opens it.
  await page.locator("main.board").click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByTestId("palette");
  await expect(palette).toBeVisible();
  await page.getByTestId("palette-input").fill("lgoin");
  const first = palette.getByTestId("palette-result").first();
  await expect(first).toContainText("Fix login bug");
  await expect(first.locator("mark")).not.toHaveCount(0);
  await page.keyboard.press("Enter");
  await expect(palette).toHaveCount(0);
  await expect(page.locator('[data-testid="item-panel"] [data-testid="item-title"]')).toHaveText("Fix login bug");
  await page.keyboard.press("Escape");
  await expect(page.locator('[data-testid="item-panel"]')).toHaveCount(0);

  // A task not loaded yet comes from the daemon's title search; Esc closes the palette.
  await page.reload();
  await expect(card(page, loginRef)).toHaveCount(1);
  await expect(card(page, rareRef)).toHaveCount(0);
  await page.keyboard.press("ControlOrMeta+k");
  await page.getByTestId("palette-input").fill("rare needle");
  const found = palette.getByTestId("palette-result").filter({ hasText: "Unloaded rare needle" });
  await expect(found).toHaveCount(1);
  await expect(found).toContainText(rareRef);
  await page.keyboard.press("Escape");
  await expect(palette).toHaveCount(0);
  await page.keyboard.press("ControlOrMeta+k");
  await page.getByTestId("palette-input").fill("rare needle");
  await expect(found).toHaveCount(1);
  await found.click();
  await expect(page.locator('[data-testid="item-panel"] [data-testid="item-title"]')).toHaveText("Unloaded rare needle");
});

// P2a: the shared top bar at narrow widths.
test("the top bar fits from 1280 down to 360 px: no page scroll, no overlap, every action reachable", async ({ page }) => {
  test.setTimeout(180_000);
  const state = readState();
  const asker = await newAgent(state, "topbar-asker", "agent", "Asker");
  // A human with a long display name (review run 1 of PR 86: it overflowed just above the collapse width).
  const viewer = await newAgent(state, "topbar-viewer", "human", "Avery Montgomery-Whitfield of Release Engineering");
  const slug = uniqueSlug("topbar-release-coordination");
  await rpc(state, "create_board", { slug, name: "Release coordination for the platform migration" });
  // A long unbroken board name (it widened the board picker's rows past the screen).
  const longName = `Supercalifragilistic${"x".repeat(60)}`;
  const longSlug = uniqueSlug("topbar-unbroken-name");
  await rpc(state, "create_board", { slug: longSlug, name: longName });
  await joinBoard(state, slug, asker);
  await joinBoard(state, slug, viewer);
  // Eight waits on the viewer: enough to fill a short screen's dropdown (review run 2 of PR 86).
  for (let i = 0; i < 8; i += 1) {
    const task = await createTask(state, slug, `Choose the storage engine ${i + 1}`, { status: "In Progress", priority: "high" });
    await rpc(state, "set_waiting", { item: `${slug}#${task.item.number}`, agent: viewer.agent.name, question: "Postgres or SQLite for the single-node build?" }, asker);
  }
  await rpc(state, "send_message", { recipients: [viewer.agent.name], subject: "Deploy window", body: "Thursday." }, asker);

  // Every visible top-bar child: inside the viewport, and no two overlapping.
  const fits = async (where: string, width: number): Promise<void> => {
    await expect(width >= 900 ? page.getByTestId("left-nav") : page.getByTestId("nav-open")).toBeVisible();
    const report = await page.evaluate(() => {
      const bar = document.querySelector("header.topbar");
      const boxes = [...(bar?.children ?? [])]
        .map((el) => ({ el, r: el.getBoundingClientRect() }))
        .filter(({ el, r }) => r.width > 0 && r.height > 0 && getComputedStyle(el).visibility !== "hidden")
        .map(({ el, r }) => ({ name: (el as HTMLElement).dataset.testid ?? el.className ?? el.tagName, left: r.left, right: r.right, top: r.top, bottom: r.bottom }));
      const overlaps: string[] = [];
      for (let i = 0; i < boxes.length; i += 1)
        for (let j = i + 1; j < boxes.length; j += 1) {
          const a = boxes[i]!;
          const b = boxes[j]!;
          if (a.left < b.right - 0.5 && b.left < a.right - 0.5 && a.top < b.bottom - 0.5 && b.top < a.bottom - 0.5) overlaps.push(`${a.name} / ${b.name}`);
        }
      const title = document.querySelector("header.topbar h1");
      return {
        scroll: document.documentElement.scrollWidth - window.innerWidth,
        outside: boxes.filter((b) => b.left < -0.5 || b.right > window.innerWidth + 0.5).map((b) => b.name),
        overlaps,
        titleWidth: title?.getBoundingClientRect().width ?? 0,
        titleText: title === null ? "" : `${title.textContent ?? ""} ${title.getAttribute("title") ?? ""}`,
      };
    });
    const at = `${where} at ${width} px`;
    expect(report.scroll, `${at}: page scrolls sideways`).toBeLessThanOrEqual(0);
    expect(report.outside, `${at}: outside the viewport`).toEqual([]);
    expect(report.overlaps, `${at}: overlapping`).toEqual([]);
    expect(report.titleWidth, `${at}: title width`).toBeGreaterThanOrEqual(48);
  };

  const more = page.locator('[data-testid="topbar-more"]');
  const menu = page.locator('[data-testid="topbar-more-menu"]');
  // A popover stays inside the viewport (review run 1 of PR 86: at narrow widths they spilled off the left).
  const inside = async (what: string, locator: ReturnType<typeof page.locator>, width: number): Promise<void> => {
    const box = await locator.boundingBox();
    expect(box, `${what} at ${width} px`).not.toBeNull();
    expect(box!.x, `${what} at ${width} px: left edge`).toBeGreaterThanOrEqual(0);
    expect(box!.x + box!.width, `${what} at ${width} px: right edge`).toBeLessThanOrEqual(width);
  };
  for (const width of [1340, 1280, 1100, 1024, 900, 899, 768, 390, 360]) {
    await page.setViewportSize({ width, height: 800 });
    await openBoard(page, state, slug, viewer);
    await expect(page.locator('[data-testid="waiting-toggle"]')).toHaveAttribute("data-count", "8");
    await fits("board view", width);
    if (width < 900) await page.getByTestId("nav-open").click();
    const rail = page.getByTestId("left-nav");
    for (const id of ["settings-toggle", "board-settings-open", "find-pr-toggle"]) await expect(rail.getByTestId(id)).toBeVisible();
    expect(await rail.evaluate((node) => node.scrollWidth - node.clientWidth)).toBeLessThanOrEqual(0);
    const badge = await rail.locator(".signed-in-initials").boundingBox();
    expect(badge!.width, `initials at ${width} px`).toBeGreaterThanOrEqual(23.5);
    // The compact markers keep a visible hint (their title).
    for (const id of ["waiting-toggle", "inbox-toggle", "find-pr-toggle"]) await expect(page.getByTestId(id)).toHaveAttribute("title", /\S/);
    // Find PR and Waiting on you open inside the viewport.
    await page.locator('[data-testid="waiting-toggle"]').click();
    await inside("Waiting on you", page.locator('[data-testid="waiting-panel"]'), width);
    await page.locator('[data-testid="waiting-toggle"]').click();
    await expect(page.locator('[data-testid="waiting-panel"]')).toHaveCount(0);
    const findPr = page.locator('[data-testid="find-pr-toggle"]');
    await findPr.click();
    await inside("Find PR", page.locator('[data-testid="find-pr"]'), width);
    await findPr.click();
    await expect(page.getByTestId("find-pr")).toHaveCount(0);
    // Compact markers keep their names (D5).
    await expect(page.locator('[data-testid="waiting-link"]')).toHaveAccessibleName("Waiting on me, 8");
    await expect(page.locator('[data-testid="waiting-toggle"]')).toHaveAccessibleName("Quick view: Waiting on me, 8");
    await expect(page.locator('[data-testid="inbox-toggle"]')).toHaveAccessibleName(/^Inbox, \d+ unread$/);
    await expect(page.locator('[data-testid="connection"]')).toContainText("Live");
    await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${viewer.agent.name}`));

    if (width < 900) await page.getByRole("button", { name: "Close navigation" }).click();
    // The board's actions: inline when there is room, else behind ⋯ (a Menu, keyboard first).
    if (width >= 572) {
      await expect(more).toBeHidden();
      for (const id of ["instructions-toggle", "activity-toggle", "members-toggle"]) await expect(page.getByTestId(id)).toBeVisible();
    } else {
      for (const id of ["instructions-toggle", "members-toggle"]) await expect(page.getByTestId(id)).toBeHidden();
      await more.focus();
      await page.keyboard.press("Enter");
      await expect(menu).toBeVisible();
      await expect(menu.getByTestId("more-instructions")).toBeFocused();
      for (const id of ["more-activity", "more-members"]) await expect(menu.getByTestId(id)).toBeVisible();
      await page.keyboard.press("Escape");
      await expect(menu).toHaveCount(0);
      await expect(more).toBeFocused();
      // A row does what its inline button does.
      await more.click();
      await menu.getByTestId("more-members").click();
      await expect(page.locator('[data-testid="members-panel"]')).toBeVisible();
      await fits("board view with the members panel", width);
    }
    await page.goto(`${state.httpUrl}/#/unified`);
    await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
    await fits("unified view", width);
    await page.goto(`${state.httpUrl}/#/`);
    await expect(page.locator("header.topbar h1")).toBeVisible();
    await fits("board picker", width);
    // The long name truncates inside its row, with the full name in its title.
    const row = page.locator(`a.board-item[data-slug="${longSlug}"]`);
    await expect(row).toBeVisible();
    const rowBox = await row.boundingBox();
    expect(rowBox!.x + rowBox!.width, `board picker row at ${width} px: right edge`).toBeLessThanOrEqual(width);
    const name = row.locator(".board-item-name");
    if (width < 768) expect(await name.evaluate((el) => el.scrollWidth > el.clientWidth), `board picker name at ${width} px: truncated`).toBe(true);
    await expect(name).toHaveAttribute("title", longName);
  }

  // A short screen (a phone in landscape): the dropdown stays on screen and scrolls inside.
  await page.setViewportSize({ width: 740, height: 360 });
  await openBoard(page, state, slug, viewer);
  await page.getByTestId("nav-open").click();
  await page.locator('[data-testid="waiting-toggle"]').click();
  const panel = page.locator('[data-testid="waiting-panel"]');
  // Opening reads the list again: wait for it to settle.
  await expect(panel.locator('[data-testid="waiting-entry"]')).toHaveCount(8);
  const box = await panel.boundingBox();
  expect(box!.y + box!.height, "Waiting on you at 740 x 360: bottom edge").toBeLessThanOrEqual(360);
  // It scrolls inside, down to its last entry.
  expect(await panel.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
    return el.scrollHeight > el.clientHeight;
  })).toBe(true);
  await expect(panel.locator('[data-testid="waiting-entry"]').last()).toBeInViewport();
});

// The entry trim: the Inbox panel, the Find PR menu and the
// lazy panels' stylesheets load with their chunks. Each opens with its own
// styling applied (a rule only its chunk's CSS has), and a chunk that fails
// to load offers Retry.
test("lazy panels load their code and stylesheet on demand, styled, with Retry on a failed chunk", async ({ page }) => {
  const state = readState();
  const slug = await createBoard(state, "lazy-css");
  const task = await createTask(state, slug, "Lazy styled task");
  const ref = `${slug}#${task.item.number}`;
  // The first Inbox open fails once, on its chunk's stylesheet (the shared
  // panels' CSS): the standard lazy error, then Retry links the stylesheet
  // again and the panel opens styled.
  let failSheet = true;
  await page.route(/\/assets\/panelStyles-[^/]*\.css$/, (route) => (failSheet ? route.abort() : route.continue()));
  // Find PR's chunk is held until released: Esc must close it while it loads.
  let releaseFind: () => void = () => undefined;
  const findHeld = new Promise<void>((resolve) => (releaseFind = resolve));
  await page.route(/\/assets\/FindPrMenu-[^/]*\.js$/, async (route) => {
    await findHeld;
    await route.continue();
  });
  await openBoard(page, state, slug);
  const lazyCss = await page.evaluate(() => [...document.querySelectorAll('link[rel="stylesheet"]')].map((l) => l.getAttribute("href") ?? "").filter((h) => h.includes("panelStyles")));
  expect(lazyCss, "the panels' stylesheet is not in the first load").toEqual([]);
  const modulePreloads = () => page.locator('link[rel="modulepreload"]').evaluateAll(
    (links) => links.map((link) => link.getAttribute("href")),
  );
  const initialPreloads = await modulePreloads();

  await page.locator('[data-testid="inbox-toggle"]').click();
  await expect(page.getByTestId("lazy-error")).toBeVisible();
  failSheet = false;
  await page.getByTestId("lazy-retry").click();
  await expect(page.getByTestId("inbox-panel")).toBeVisible();
  // `.inbox-list { list-style: none }` lives only in inbox-panel.css.
  await expect(page.getByTestId("inbox-panel").locator(".inbox-list, [data-testid=inbox-empty]").first()).toBeVisible();
  expect(await modulePreloads(), "opening Inbox adds no JavaScript dependency preload hints").toEqual(initialPreloads);
  expect(await page.evaluate(() => document.querySelector(".inbox-body")?.getBoundingClientRect().width ?? 0)).toBeGreaterThan(0);
  expect(await page.evaluate(() => getComputedStyle(document.querySelector(".inbox-body")!).paddingTop)).toBe("0px");
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("inbox-panel")).toHaveCount(0);
  await expect(page.getByTestId("inbox-toggle")).toBeFocused();

  // Find PR: Esc closes the menu while its chunk
  // loads; the menu then loads on open and keeps its text while closed.
  await page.locator('[data-testid="find-pr-toggle"]').click();
  await expect(page.getByTestId("find-pr").getByTestId("lazy-loading")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("find-pr")).toHaveCount(0);
  releaseFind();
  await page.locator('[data-testid="find-pr-toggle"]').click();
  await page.getByTestId("find-pr-input").fill("owner/repo#1");
  await page.locator('[data-testid="find-pr-toggle"]').click();
  await expect(page.getByTestId("find-pr")).toHaveCount(0);
  await page.locator('[data-testid="find-pr-toggle"]').click();
  await expect(page.getByTestId("find-pr-input")).toHaveValue("owner/repo#1");
  await page.keyboard.press("Escape");

  // The item panel brings attachments.css (`.attachments-section`'s rounded corners, `--radius-sm`).
  await card(page, ref).click();
  const section = page.locator('[data-testid="item-panel"] [data-testid="attachments-section"]');
  await expect(section).toBeVisible();
  const radius = await section.evaluate((el) => [getComputedStyle(el).borderTopLeftRadius, getComputedStyle(document.documentElement).getPropertyValue("--radius-sm").trim()]);
  expect(radius[0]).not.toBe("0px");
  expect(radius[0]).toBe(radius[1]);
  await page.keyboard.press("Escape");

  // Board activity brings activity.css (`.activity-filters` is a flex row).
  await page.locator('[data-testid="activity-toggle"]').click();
  const filters = page.locator(".activity-filters").first();
  await expect(filters).toBeVisible();
  expect(await filters.evaluate((el) => getComputedStyle(el).display)).toBe("flex");
  await page.locator('[data-testid="activity-toggle"]').click();

  // The settings page brings board-settings-page.css (`.board-settings` is a grid).
  await page.locator('[data-testid="board-settings-open"]').click();
  const settings = page.locator(".board-settings").first();
  await expect(settings).toBeVisible();
  expect(await settings.evaluate((el) => getComputedStyle(el).display)).toBe("grid");
  const loaded = await page.evaluate(() => [...document.querySelectorAll('link[rel="stylesheet"]')].map((l) => l.getAttribute("href") ?? "").filter((h) => h.includes("panelStyles")));
  expect(loaded.length, "the panels' stylesheet loaded once").toBe(1);
});

const unavailableStop = (reason: string) => ({
  ok: false,
  error: { code: "unavailable", message: `forced ${reason}`, details: { reason }, retryable: true },
});

/** Delays each `get_unified_column` request, counts the requests in flight, and answers some with a forced stop. */
async function watchUnifiedPages(page: Page, answer: (category: string) => object | undefined) {
  const seen = { inFlight: 0, most: 0, order: [] as string[] };
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string; params?: { category?: string } } | null;
    if (body?.method !== "get_unified_column") return route.continue();
    const category = body.params?.category ?? "?";
    seen.inFlight += 1;
    seen.most = Math.max(seen.most, seen.inFlight);
    seen.order.push(category);
    try {
      await new Promise((resolve) => setTimeout(resolve, 150));
      const forced = answer(category);
      if (forced !== undefined) {
        await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify(forced) });
        return;
      }
      await route.fulfill({ response: await route.fetch() });
    } finally {
      seen.inFlight -= 1;
    }
  });
  return seen;
}

test("unified: at most two pages in flight; query_busy retries by itself, query_budget one time then Retry", async ({ page }) => {
  const state = readState();
  const slug = await createBoard(state, "unified-load");
  await createTask(state, slug, "Queued one", { status: "Queued" });
  let busyLeft = 2;
  const seen = await watchUnifiedPages(page, (category) => {
    if (category === "queued" && busyLeft > 0) {
      busyLeft -= 1;
      return unavailableStop("query_busy");
    }
    return category === "review" ? unavailableStop("query_budget") : undefined;
  });
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/unified`);
  // Two forced query_busy answers, then the third request loads the Queued
  // column with no error. Other tests' boards can fill its first page, so
  // the check is that it shows cards, not this task's card.
  await expect.poll(() => seen.order.filter((category) => category === "queued").length, { timeout: 15_000 }).toBe(3);
  await expect(column(page, "Queued").locator("article.card").first()).toBeVisible({ timeout: 15_000 });
  await expect(column(page, "Queued").locator('[data-testid="page-error"]')).toHaveCount(0);
  // query_budget: one automatic retry, then the manual Retry.
  const review = column(page, "Review");
  await expect(review.locator('[data-testid="page-error"]')).toHaveCount(1, { timeout: 15_000 });
  expect(seen.order.filter((category) => category === "review")).toHaveLength(2);
  await review.locator("button.retry").click();
  await expect.poll(() => seen.order.filter((category) => category === "review").length, { timeout: 10_000 }).toBe(4);
  await expect(review.locator('[data-testid="page-error"]')).toHaveCount(1);
  expect(seen.most).toBeLessThanOrEqual(2);
  await page.unrouteAll({ behavior: "ignoreErrors" });
});
