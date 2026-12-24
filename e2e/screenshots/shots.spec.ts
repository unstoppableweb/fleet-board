import { existsSync, mkdirSync, readFileSync } from "node:fs";
import { extname, join } from "node:path";
import { test, expect, type Page } from "@playwright/test";
import { authorize, pickItemAction, column, createBoard, createTask, dragCard, joinBoard, moveItem, newAgent, openBoard, openFeedGroups, readState, rpc, seedProject, uniqueSlug, upload } from "../helpers";
import { E2E_HUMAN, registerAgent } from "../rpc";

/** How long the dependency picker's list is given to answer before its screenshot. */
const PICKER_ANSWER_MS = 400;
const statuses = ["Backlog", "Queued", "In Progress", "In Review", "Blocked", "Done"];
const priorities = ["low", "medium", "high", "urgent"];

const INSTRUCTIONS = [
  "# Release board",
  "",
  "1. Claim a task before you edit it (`board task claim`).",
  "2. Move it to In Review with a message that links the PR.",
  "3. Reviewers own the In Review column; never merge your own work.",
  "",
  "Report blockers in the task's comments and move it to Blocked.",
].join("\n");

test("captures the task view, project view, join prompt, inbox and dark theme", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  const state = readState();
  // This run has its own daemon, so plain agent names are free.
  const agents = ["orchestrator", "builder-1", "builder-2", "designer-1", "reviewer"];
  for (const name of agents) await registerAgent(state.socket, name, name === "designer-1" || name === "reviewer" ? "human" : "agent");

  const board = uniqueSlug("ui-shots");
  await rpc(state, "create_board", { slug: board, name: "Fleet board demo", instructions: INSTRUCTIONS });
  await rpc(state, "create_label", { board, name: "type" });
  for (const [name, color] of [["bug", "#d64545"], ["feature", "#2f86d6"], ["chore", "#8a919c"]]) {
    await rpc(state, "create_label", { board, name, color, group: "type" });
  }
  for (const [name, color] of [["release", "#2f9e5b"], ["docs", "#d38a12"], ["ui", "#7c5cdb"], ["quality", "#0b8a8a"]]) {
    await rpc(state, "create_label", { board, name, color });
  }

  const release = await rpc(state, "create_item", {
    board, kind: "project", title: "Release 2.0", status: "Active", owner: "orchestrator",
    subscribers: ["reviewer"], priority: "urgent", labels: ["release", "feature"],
  });
  const releaseRef = `${board}#${release.item.number}`;
  const docs = await rpc(state, "create_item", {
    board, kind: "project", title: "Documentation overhaul", status: "Planned", owner: "designer-1", labels: ["docs"],
  });
  await rpc(state, "create_item", { board, kind: "project", title: "Accessibility audit", status: "In Review", owner: "reviewer", labels: ["ui", "quality"] });
  await rpc(state, "create_item", { board, kind: "project", title: "Q3 clean-up", status: "Done", labels: ["chore"] });

  const parent = await createTask(state, board, "Coordinate the release", {
    status: "Backlog", owner: "orchestrator", subscribers: ["reviewer", "builder-1"], priority: "urgent",
    labels: ["release", "feature"], project: releaseRef,
  });
  const parentRef = `${board}#${parent.item.number}`;
  const childOne = await createTask(state, board, "Prepare the change list", {
    status: "Queued", owner: "builder-1", priority: "high", labels: ["docs"], parent: parentRef, project: releaseRef,
  });
  const childTwo = await createTask(state, board, "Review the implementation", {
    status: "In Progress", owner: "reviewer", priority: "medium", labels: ["quality"], parent: parentRef, project: releaseRef,
  });
  await rpc(state, "add_comment", { item: parentRef, body: "The release is waiting on the final review." });
  await rpc(state, "add_comment", { item: `${board}#${childOne.item.number}`, body: "Checklist is ready.", kind: "progress" });
  await rpc(state, "add_comment", { item: `${board}#${childTwo.item.number}`, body: "Implementation notes are attached." });
  const titles = [
    "Confirm deployment checks", "Update the integration notes", "Close out the follow-up",
    "Check the release metrics", "Verify the accessibility pass", "Prepare the handoff",
  ];
  const typeLabels = ["bug", "feature", "chore"];
  for (let start = 0; start < 37; start += 20) {
    const batchEnd = Math.min(start + 20, 37);
    await Promise.all(Array.from({ length: batchEnd - start }, (_, offset) => {
      const index = start + offset;
      return rpc(state, "create_item", {
        board,
        kind: "task",
        title: titles[index % titles.length],
        status: statuses[index % statuses.length],
        owner: index % 3 === 2 ? undefined : ["builder-2", "designer-1"][index % 2],
        subscribers: index % 4 === 0 ? ["reviewer"] : [],
        priority: priorities[index % priorities.length],
        labels: [typeLabels[index % 3], index % 2 === 0 ? "release" : "ui"],
        project: index % 3 === 0 ? releaseRef : index % 3 === 1 ? `${board}#${docs.item.number}` : undefined,
      });
    }));
  }

  await page.setViewportSize({ width: 1600, height: 1000 });
  await openBoard(page, state, board);
  await expect(page.locator("article.card")).toHaveCount(40, { timeout: 10_000 });
  await page.screenshot({ path: join(output, "board.png"), animations: "disabled" });

  const liveCreated = await createTask(state, board, "Live update task", { status: "Backlog", labels: ["ui"], owner: "builder-2" });
  const liveReference = `${board}#${liveCreated.item.number}`;
  await expect(page.locator(`article.card[data-ref="${liveReference}"]`)).toBeVisible();
  await moveItem(state, liveReference, "In Review");
  await expect(column(page, "In Review").locator(`article.card[data-ref="${liveReference}"]`)).toBeVisible();
  await page.screenshot({ path: join(output, "board-live-update.png"), animations: "disabled" });

  await dragCard(page, parentRef, "In Review");
  await expect(column(page, "In Review").locator(`article.card[data-ref="${parentRef}"]`)).toBeVisible();
  await expect(page.locator("article.card.pending")).toHaveCount(0);
  await page.screenshot({ path: join(output, "board-after-drag.png"), animations: "disabled" });

  await page.locator('[data-testid="label-filter"]').selectOption({ label: "type › bug" });
  await expect(page.locator('article.card[data-ref]').first()).toBeVisible();
  await page.screenshot({ path: join(output, "board-label-filter.png"), animations: "disabled" });
  await page.locator('[data-testid="clear-filters"]').click();

  await page.locator('[data-testid="instructions-toggle"]').click();
  await expect(page.locator('[data-testid="instructions-panel"]')).toBeVisible();
  await page.screenshot({ path: join(output, "board-instructions.png"), animations: "disabled" });
  await page.locator('[data-testid="instructions-toggle"]').click();

  await page.locator('[data-testid="kind-toggle"] a[data-kind="project"]').click();
  await expect(page.locator('main.board[data-kind="project"][data-loaded="true"]')).toBeVisible();
  await expect(page.locator("article.card")).toHaveCount(4);
  await page.screenshot({ path: join(output, "board-projects.png"), animations: "disabled" });

  // A fresh human who has not joined: the instructions and the join button.
  const visitor = await newAgent(state, "visitor", "human", "Vic Visitor");
  const joinContext = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
  try {
    const joinPage = await joinContext.newPage();
    await openBoard(joinPage, state, board, visitor);
    await expect(joinPage.locator('[data-testid="join-prompt"]')).toBeVisible();
    await joinPage.screenshot({ path: join(output, "board-join.png"), animations: "disabled" });
  } finally {
    await joinContext.close();
  }
  await joinBoard(state, board, visitor);

  // The inbox: the signed-in human subscribes to the release task; agents comment,
  // move it with a message and write to it directly. Some are read already.
  const bot = await registerAgent(state.socket, "release-bot", "agent");
  const qa = await registerAgent(state.socket, "qa-agent", "agent");
  await joinBoard(state, board, bot);
  await joinBoard(state, board, qa);
  // At `all`: the inbox shots show its comment notifications too.
  await rpc(state, "add_subscribers", { item: parentRef, agents: [E2E_HUMAN], level: "all" });
  const early = await rpc(state, "send_message", {
    recipients: [E2E_HUMAN], subject: "Deploy window", body: "The deploy window opens Thursday at 14:00 UTC.",
  }, bot);
  await rpc(state, "add_comment", { item: parentRef, body: "Change list drafted; waiting on two reviews." }, qa);
  const readFirst = (await rpc(state, "list_inbox", { unread_only: true })).items.map((m: { id: string }) => m.id);
  await rpc(state, "mark_read", { ids: readFirst.length > 0 ? readFirst : early.ids });
  await rpc(state, "add_comment", { item: parentRef, body: "Security sign-off is still pending." }, bot);
  await rpc(state, "send_message", {
    recipients: [E2E_HUMAN], subject: "Release checklist", body: "All checks are green except the accessibility pass.",
    about: parentRef,
  }, qa);
  await rpc(state, "move_item", {
    item: parentRef, to: { status: "Blocked" }, message: "Blocked on the security sign-off; see the review thread.",
  }, bot);

  await openBoard(page, state, board);
  const inboxToggle = page.locator('[data-testid="inbox-toggle"]');
  await expect(inboxToggle).toHaveAttribute("data-stream", "live");
  await expect(inboxToggle).toHaveAttribute("data-unread", "3");
  await page.screenshot({ path: join(output, "inbox-badge.png"), animations: "disabled" });
  await inboxToggle.click();
  const inboxPanel = page.locator('[data-testid="inbox-panel"]');
  await expect(inboxPanel.locator('[data-testid="inbox-item"]')).toHaveCount(5);
  await expect(inboxPanel.locator('[data-testid="inbox-item"] .inbox-from', { hasText: "@qa-agent" })).toBeVisible();
  await page.screenshot({ path: join(output, "inbox-panel.png"), animations: "disabled" });
  await inboxPanel.locator('[data-testid="inbox-item"][data-topic="status"]').click();
  await expect(inboxPanel.locator('[data-testid="message-body"]')).toContainText("Blocked on the security sign-off");
  await expect(inboxPanel.locator('[data-testid="inbox-ref"]')).toBeVisible();
  await page.screenshot({ path: join(output, "inbox-message.png"), animations: "disabled" });
  await inboxPanel.locator('[data-testid="inbox-back"]').click();

  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    const darkPage = await darkContext.newPage();
    await openBoard(darkPage, state, board);
    await darkPage.screenshot({ path: join(output, "board-dark.png"), animations: "disabled" });
    await darkPage.locator('[data-testid="kind-toggle"] a[data-kind="project"]').click();
    await expect(darkPage.locator('main.board[data-kind="project"][data-loaded="true"]')).toBeVisible();
    await darkPage.screenshot({ path: join(output, "board-projects-dark.png"), animations: "disabled" });
    const darkToggle = darkPage.locator('[data-testid="inbox-toggle"]');
    await expect(darkToggle).toHaveAttribute("data-unread", "2");
    await darkToggle.click();
    await expect(darkPage.locator('[data-testid="inbox-panel"] [data-testid="inbox-item"]')).toHaveCount(5);
    await expect(darkPage.locator('[data-testid="inbox-panel"] .inbox-from', { hasText: "@qa-agent" })).toBeVisible();
    await darkPage.screenshot({ path: join(output, "inbox-panel-dark.png"), animations: "disabled" });
    await darkPage.locator('[data-testid="inbox-panel"] [data-testid="inbox-item"][data-topic="status"]').click();
    await expect(darkPage.locator('[data-testid="message-body"]')).toContainText("Blocked on the security sign-off");
    await darkPage.screenshot({ path: join(output, "inbox-message-dark.png"), animations: "disabled" });
  } finally {
    await darkContext.close();
  }
});

test("captures the list view at desktop and phone widths in both themes", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(90_000);
  const state = readState();
  const board = await createBoard(state, "list-shots", { name: "Release checklist" });
  const owner = await newAgent(state, "writer");
  await joinBoard(state, board, owner);
  await rpc(state, "create_label", { board, name: "docs" });
  await createTask(state, board, "Draft the release notes", { status: "Backlog", labels: ["docs"], owner: owner.agent.name });
  await createTask(state, board, "Update the migration guide for the next release", { status: "Backlog", labels: ["docs"] });
  await createTask(state, board, "Check the deployment instructions", { status: "Queued" });
  await createTask(state, board, "Review the upgrade steps", { status: "In Progress" });

  for (const colorScheme of ["light", "dark"] as const) {
    for (const width of [1440, 390]) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme });
      try {
        const page = await context.newPage();
        await openBoard(page, state, board);
        await page.getByRole("button", { name: "List", exact: true }).click();
        const rows = page.getByTestId("list-view").getByRole("row");
        await expect(rows.first()).toBeVisible();
        await page.keyboard.press("j");
        await expect(rows.first()).toHaveAttribute("aria-selected", "true");
        await page.screenshot({ path: join(output, `board-list-${width}-${colorScheme}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

test("captures the unified list view at desktop and phone widths in both themes", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const alpha = await createBoard(state, "unified-list-shots-a", { name: "Platform" });
  const beta = uniqueSlug("unified-list-shots-b");
  await rpc(state, "create_board", {
    slug: beta,
    name: "Release Ops",
    task_statuses: [
      { name: "Todo", category: "queued" },
      { name: "Doing", category: "active" },
      { name: "Shipped", category: "done" },
    ],
  });
  const owner = await newAgent(state, "unified-writer");
  await joinBoard(state, alpha, owner);
  await joinBoard(state, beta, owner);
  await rpc(state, "create_label", { board: alpha, name: "docs", color: "#d38a12" });
  await rpc(state, "create_label", { board: beta, name: "release", color: "#2f9e5b" });
  await createTask(state, alpha, "Draft the upgrade checklist", { status: "Queued", priority: "high", labels: ["docs"], owner: owner.agent.name });
  await createTask(state, beta, "Verify the rollout schedule", { status: "Todo", priority: "urgent", labels: ["release"] });
  await createTask(state, alpha, "Audit keyboard focus return", { status: "In Progress", owner: owner.agent.name });
  await createTask(state, beta, "Run final staging checks", { status: "Doing", labels: ["release"] });
  const alphaView = await rpc(state, "get_board_view", { board: alpha, kind: "task" });
  const betaView = await rpc(state, "get_board_view", { board: beta, kind: "task" });

  for (const colorScheme of ["light", "dark"] as const) {
    for (const width of [1440, 390]) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme });
      try {
        const page = await context.newPage();
        await authorize(page, state);
        await page.addInitScript(
          ([aId, bId]: [string, string]) => {
            localStorage.setItem("board.unified.boards", JSON.stringify([aId, bId]));
            localStorage.setItem("board.view.unified", JSON.stringify({ list: true }));
          },
          [alphaView.board.id, betaView.board.id] as [string, string],
        );
        await page.goto(`${state.httpUrl}/#/unified`);
        await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live", { timeout: 10_000 });
        const rows = page.getByTestId("list-view").getByRole("row");
        await expect(rows.first()).toBeVisible({ timeout: 10_000 });
        await page.keyboard.press("j");
        await expect(rows.first()).toHaveAttribute("aria-selected", "true");
        await page.screenshot({ path: join(output, `unified-list-${width}-${colorScheme}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

const DESCRIPTION = [
  "## Goal",
  "",
  "Ship the **release notes** and the _migration guide_ with 2.0.",
  "",
  "- Draft the change list from merged PRs",
  "- Check every `breaking` change has a migration step",
  "  - config renames",
  "  - removed flags",
  "",
  "```sh",
  "board item list --label release",
  "```",
  "",
  "> Raw HTML stays text: <script>alert(1)</script>",
  "",
  "Tracking: https://example.com/release/2.0 and [the design doc](https://example.com/design).",
].join("\n");

test("captures the item detail panel, pickers, drop message, instructions editor and dark theme", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  const state = readState();
  const writer = await newAgent(state, "docs-writer", "agent", "Docs Writer");
  test.setTimeout(120_000);
  const lead = await newAgent(state, "release-lead", "human", "Riley Lead");
  const qa = await newAgent(state, "qa-checker", "agent", "QA Checker");
  const board = uniqueSlug("ui-detail");
  await rpc(state, "create_board", { slug: board, name: "Release 2.0", instructions: INSTRUCTIONS });
  await joinBoard(state, board, writer);
  await rpc(state, "create_label", { board, name: "release", color: "#2f9e5b" });
  await rpc(state, "create_label", { board, name: "docs", color: "#d38a12" });
  const project = await rpc(state, "create_item", { board, kind: "project", title: "Release 2.0", status: "Active" });
  for (const title of ["Tag the release", "Update the changelog"]) await createTask(state, board, title, { status: "Queued" });
  const item = await rpc(state, "create_item", {
    board, kind: "task", title: "Write the 2.0 release notes", status: "Backlog", priority: "high",
    labels: ["release", "docs"], project: `${board}#${project.item.number}`, description: DESCRIPTION,
    owner: writer.agent.name, subscribers: [lead.agent.name],
    links: [
      { kind: "pr", target: "https://example.com/pr/412", title: "PR #412: release notes" },
      { kind: "branch", target: "docs/release-2.0" },
    ],
  });
  const ref = `${board}#${item.item.number}`;
  await rpc(state, "add_comment", { item: ref, body: "Draft is up; the **migration** section still needs examples." }, writer);
  await rpc(state, "move_item", { item: ref, to: { status: "In Progress" }, message: "Picked up after the freeze." }, writer);
  await rpc(state, "add_comment", { item: ref, body: "Examples added for the config renames.", kind: "progress" }, writer);
  await rpc(state, "move_item", { item: ref, to: { status: "In Review" }, message: "Ready for review: see PR #412." }, writer);
  await rpc(state, "add_comment", { item: ref, body: "Looks good; one typo in the intro." });

  await page.setViewportSize({ width: 1600, height: 1000 });
  await openBoard(page, state, board);
  await page.locator(`article.card[data-ref="${ref}"]`).click();
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true");
  await expect(panel.locator('[data-testid="history-message"]')).toHaveCount(2);
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(3);
  await expect(panel.locator('[data-testid="owner-picker"]')).toBeEnabled();
  await page.screenshot({ path: join(output, "item-detail.png"), animations: "disabled" });
  await panel.locator(".panel-body").evaluate((body) => body.scrollTo(0, body.scrollHeight));
  await page.screenshot({ path: join(output, "item-detail-history.png"), animations: "disabled" });
  await panel.locator(".panel-body").evaluate((body) => body.scrollTo(0, 0));

  // The pickers, with an added subscriber and the signed-in human subscribed.
  await panel.getByTestId("subscriber-picker").click();
  await page.getByTestId("subscriber-menu").locator(`[data-testid="subscriber-option"][data-agent="${qa.agent.id}"]`).click();
  await expect(panel.locator(`[data-testid="subscriber-chip"][data-agent="${qa.agent.id}"]`)).toBeVisible();
  await panel.locator('[data-testid="subscribe-toggle"]').click();
  await expect(panel.locator('[data-testid="subscribe-toggle"]')).toHaveText("Unsubscribe");
  await panel.locator('[data-testid="subscriber-picker"]').focus();
  await panel.locator('[data-testid="item-fields"]').screenshot({ path: join(output, "item-pickers.png"), animations: "disabled" });

  // Reassigning the writer's item asks first (the owner guard); cancelled, nothing changes.
  await panel.getByTestId("owner-picker").click();
  await page.getByTestId("owner-menu").locator(`[data-testid="owner-option"][data-agent="${lead.agent.id}"]`).click();
  await expect(page.locator('[data-testid="steal-confirm"]')).toBeVisible();
  await page.screenshot({ path: join(output, "item-steal-confirm.png"), animations: "disabled" });
  await page.locator('[data-testid="steal-confirm-cancel"]').click();
  await expect(page.locator('[data-testid="steal-confirm"]')).toHaveCount(0);

  // Editing the description.
  await panel.locator('[data-testid="description-edit"]').click();
  await expect(panel.locator('[data-testid="description-editor"]')).toBeVisible();
  await page.screenshot({ path: join(output, "item-description-edit.png"), animations: "disabled" });
  await panel.locator('[data-testid="description-cancel"]').click();
  await panel.locator('[data-testid="item-close"]').click();
  await expect(panel).toHaveCount(0);

  // The drop-message prompt.
  await page.locator('[data-testid="settings-toggle"]').click();
  await page.locator('[data-testid="setting-drop-message"]').check();
  await page.screenshot({ path: join(output, "settings-menu.png"), animations: "disabled" });
  await page.locator('[data-testid="settings-toggle"]').click();
  const tag = (await rpc(state, "list_items", { board, kind: "task", status: "Queued" })).items[0];
  await dragCard(page, `${board}#${tag.number}`, "In Progress");
  const dialog = page.locator('[data-testid="drop-message"]');
  await expect(dialog).toBeVisible();
  await dialog.locator('[data-testid="drop-message-text"]').fill("Starting now; the tag waits for the notes.");
  await page.screenshot({ path: join(output, "drop-message.png"), animations: "disabled" });
  await dialog.locator('[data-testid="drop-message-move"]').click();
  await expect(dialog).toHaveCount(0);

  // The instructions: read in the header's panel, edited on the settings page.
  await page.locator('[data-testid="instructions-toggle"]').click();
  const instructions = page.locator('[data-testid="instructions-panel"]');
  await expect(instructions.locator('[data-testid="instructions-text"] h3')).toBeVisible();
  await page.screenshot({ path: join(output, "instructions-rendered.png"), animations: "disabled" });
  await instructions.locator('[data-testid="instructions-edit"]').click();
  await page.locator('[data-testid="settings-instructions-edit"]').click();
  await expect(page.locator('[data-testid="instructions-editor"]')).toBeVisible();
  await page.screenshot({ path: join(output, "instructions-editor.png"), animations: "disabled" });
  await page.locator('[data-testid="instructions-cancel"]').click();

  // The board settings page: General, then the statuses.
  await page.locator('[data-testid="settings-nav"][data-section="general"]').click();
  await expect(page.locator('[data-testid="settings-general"]')).toBeVisible();
  await page.screenshot({ path: join(output, "board-settings.png"), animations: "disabled" });
  await page.locator('[data-testid="settings-nav"][data-section="statuses"]').click();
  await expect(page.locator('[data-testid="status-row"]').first()).toBeVisible();
  await page.screenshot({ path: join(output, "board-settings-statuses.png"), animations: "disabled" });
  await page.locator('[data-testid="settings-back"]').click();

  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    const darkPage = await darkContext.newPage();
    await openBoard(darkPage, state, board);
    await darkPage.locator(`article.card[data-ref="${ref}"]`).click();
    const darkPanel = darkPage.locator('[data-testid="item-panel"]');
    await expect(darkPanel).toHaveAttribute("data-loaded", "true");
    await expect(darkPanel.locator('[data-testid="comment"]')).toHaveCount(3);
    await expect(darkPanel.locator('[data-testid="owner-picker"]')).toBeEnabled();
    await darkPage.screenshot({ path: join(output, "item-detail-dark.png"), animations: "disabled" });
    await darkPanel.locator('[data-testid="item-close"]').click();
    await darkPage.locator('[data-testid="instructions-toggle"]').click();
    await darkPage.locator('[data-testid="instructions-edit"]').click();
    await darkPage.locator('[data-testid="settings-instructions-edit"]').click();
    await expect(darkPage.locator('[data-testid="instructions-editor"]')).toBeVisible();
    await darkPage.screenshot({ path: join(output, "instructions-editor-dark.png"), animations: "disabled" });
    await darkPage.locator('[data-testid="settings-nav"][data-section="statuses"]').click();
    await expect(darkPage.locator('[data-testid="status-row"]').first()).toBeVisible();
    await darkPage.screenshot({ path: join(output, "board-settings-dark.png"), animations: "disabled" });
  } finally {
    await darkContext.close();
  }
});

test("captures PR chips on cards, the panel's PR section and Find PR results, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const builder = await newAgent(state, "pr-builder", "agent", "PR Builder");
  const board = uniqueSlug("ui-prs");
  const other = uniqueSlug("ui-prs-docs");
  await rpc(state, "create_board", { slug: board, name: "Release 2.1", instructions: INSTRUCTIONS });
  await rpc(state, "create_board", { slug: other, name: "Docs site" });
  await joinBoard(state, board, builder);
  await rpc(state, "create_label", { board, name: "release", color: "#2f9e5b" });
  await rpc(state, "create_label", { board, name: "api", color: "#2f86d6" });
  const tasks: Array<{ title: string; status: string; prs: string[]; labels?: string[]; priority?: string }> = [
    { title: "Paginate the search endpoint", status: "In Review", prs: ["fleet-org/board-api#412", "fleet-org/board-api#415", "fleet-org/board-web#88", "fleet-org/board-cli#21"], labels: ["api"], priority: "high" },
    { title: "Cache board views", status: "In Progress", prs: ["https://github.com/Fleet-Org/Board-API/pull/398/files"], labels: ["api"] },
    { title: "Release notes for 2.1", status: "Queued", prs: ["fleet-org/board-docs#57", "fleet-org/board-api#412"], labels: ["release"], priority: "medium" },
    { title: "Fix the flaky drag test", status: "Done", prs: ["fleet-org/board-web#80"] },
    { title: "Plan the 2.2 milestone", status: "Backlog", prs: [] },
    { title: "Audit the token rotation", status: "Blocked", prs: ["fleet-org/board-api#377"], priority: "urgent" },
  ];
  for (const t of tasks) {
    await createTask(state, board, t.title, { status: t.status, pull_requests: t.prs, labels: t.labels, priority: t.priority }, builder);
  }
  await createTask(state, other, "Document pagination", { status: "In Progress", pull_requests: ["fleet-org/board-api#412", "fleet-org/board-docs#60"] });
  const main = (await rpc(state, "list_items", { board, kind: "task", pull_request: "fleet-org/board-api#415" })).items[0];
  const mainRef = `${board}#${main.number}`;

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await expect(target.locator('[data-testid="pr-chip"]').first()).toBeVisible();
    await target.screenshot({ path: join(output, `board-prs${suffix}.png`), animations: "disabled" });
    await target.locator('[data-testid="pr-filter"]').fill("fleet-org/board-api");
    await expect(target.locator("article.card")).toHaveCount(4);
    await target.screenshot({ path: join(output, `board-pr-filter${suffix}.png`), animations: "disabled" });
    await target.locator('[data-testid="clear-filters"]').click();
    await target.locator(`article.card[data-ref="${mainRef}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await expect(panel.locator('[data-testid="pr-entry"]')).toHaveCount(4);
    await panel.locator('[data-testid="pr-open"]').click();
    await panel.locator('[data-testid="pr-input"]').fill("fleet-org/board-api#0");
    await panel.locator('[data-testid="pr-add"]').click();
    await expect(panel.locator('[data-testid="pr-invalid"]')).toBeVisible();
    await panel.locator('[data-testid="pr-section"]').screenshot({ path: join(output, `item-prs${suffix}.png`), animations: "disabled" });
    await target.screenshot({ path: join(output, `item-detail-prs${suffix}.png`), animations: "disabled" });
    // The typed reference is a draft (#93): clear it, or Close asks before it drops it.
    await panel.locator('[data-testid="pr-input"]').fill("");
    await panel.locator('[data-testid="item-close"]').click();
    await target.locator('[data-testid="find-pr-toggle"]').click();
    await target.locator('[data-testid="find-pr-input"]').fill("fleet-org/board-api#412");
    await target.locator('[data-testid="find-pr-submit"]').click();
    await expect(target.locator('[data-testid="find-pr-result"]')).toHaveCount(3);
    await target.screenshot({ path: join(output, `find-pr${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures the item activity feed with its values and diff, and the board activity panel, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const builder = await newAgent(state, "act-builder", "agent", "Builder");
  const reviewer = await newAgent(state, "act-reviewer", "agent", "Reviewer");
  const board = uniqueSlug("ui-activity");
  await rpc(state, "create_board", { slug: board, name: "Release 2.2", instructions: INSTRUCTIONS });
  await joinBoard(state, board, builder);
  await joinBoard(state, board, reviewer);
  await rpc(state, "create_label", { board, name: "bug", color: "#d64545" });
  await rpc(state, "create_label", { board, name: "feature", color: "#2f86d6" });
  await rpc(state, "create_label", { board, name: "api", color: "#7c5cdb" });
  const apiProject = await rpc(state, "create_item", { board, kind: "project", title: "API hardening", status: "Active" });
  const webProject = await rpc(state, "create_item", { board, kind: "project", title: "Web polish", status: "Active" });
  const item = await createTask(state, board, "Rate-limit the search endpoint", {
    status: "Backlog", labels: ["feature"], project: `${board}#${webProject.item.number}`,
  });
  const ref = `${board}#${item.item.number}`;
  await rpc(state, "update_item", { item: ref, description: "Limit search to 10 requests per second.\nReturn 429 with Retry-After." }, builder);
  await rpc(state, "set_owner", { item: ref, owner: builder.agent.id });
  await moveItem(state, ref, "In Progress", builder);
  await rpc(state, "update_item", { item: ref, add_labels: ["bug", "api"], remove_labels: ["feature"], priority: "high" }, builder);
  await rpc(state, "update_item", { item: ref, project: `${board}#${apiProject.item.number}` }, builder);
  await rpc(state, "add_comment", { item: ref, body: "Token bucket per agent; the **limits** live in settings." }, builder);
  await rpc(state, "update_item", { item: ref, title: "Rate-limit search and list endpoints" }, builder);
  await rpc(state, "update_item", { item: ref, description: "Limit search and list to 10 requests per second per agent.\nReturn 429 with Retry-After.\nLog nothing about the caller's token." }, builder);
  await rpc(state, "update_item", { item: ref, add_pull_requests: ["fleet-org/board-api#431"] }, builder);
  await rpc(state, "move_item", { item: ref, to: { status: "In Review" }, message: "Ready: see fleet-org/board-api#431." }, builder);
  await rpc(state, "claim_item", { item: ref, steal: true }, reviewer);
  await rpc(state, "add_comment", { item: ref, body: "Reviewing now.", kind: "progress" }, reviewer);
  for (const title of ["Paginate audit log", "Document limits", "Retry budget for webhooks"]) {
    const other = await createTask(state, board, title, { status: "Queued" }, builder);
    await rpc(state, "claim_item", { item: `${board}#${other.item.number}` }, builder);
  }

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await target.locator(`article.card[data-ref="${ref}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await expect(panel.locator('[data-testid="comment"]')).toHaveCount(2);
    const feed = panel.locator('[data-testid="activity-section"]');
    await feed.scrollIntoViewIfNeeded();
    await target.screenshot({ path: join(output, `item-activity${suffix}.png`), animations: "disabled" });
    if (suffix === "") {
      // The feed collapses runs of events into groups: open them, so the revision toggles show.
      await openFeedGroups(target);
      await panel.locator('[data-testid="revision-toggle"]').last().click();
      await expect(panel.locator('[data-testid="diff-line"]').first()).toBeVisible();
      await panel.locator('[data-testid="revision-diff"]').scrollIntoViewIfNeeded();
      await target.screenshot({ path: join(output, "item-activity-diff.png"), animations: "disabled" });
    }
    await panel.locator('[data-testid="item-close"]').click();
    await target.locator('[data-testid="activity-toggle"]').click();
    const activity = target.locator('[data-testid="activity-panel"]');
    await expect(activity.locator('[data-testid="activity-entry"]').first()).toBeVisible();
    await target.screenshot({ path: join(output, `board-activity${suffix}.png`), animations: "disabled" });
    if (suffix === "") {
      await activity.locator('[data-testid="activity-filter"][data-kind="handoff"]').click();
      await expect(activity.locator('[data-testid="activity-body"]')).toHaveAttribute("data-loaded", "true");
      await expect(activity.locator('[data-testid="activity-entry"][data-kind="item_claimed"]').first()).toBeVisible();
      await expect(activity.locator('[data-testid="activity-entry"][data-kind="item_moved"]')).toHaveCount(0);
      await target.screenshot({ path: join(output, "board-activity-handoff.png"), animations: "disabled" });
    }
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures blocked cards and the panel's dependencies with a refused cycle, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const board = uniqueSlug("ui-deps");
  await rpc(state, "create_board", { slug: board, name: "Release 2.2", instructions: INSTRUCTIONS });
  await rpc(state, "create_label", { board, name: "api", color: "#2f86d6" });
  const task = async (title: string, status: string, options: Record<string, unknown> = {}): Promise<string> =>
    `${board}#${(await createTask(state, board, title, { status, ...options })).item.number}`;
  const schema = await task("Design the dependency schema", "Done", { labels: ["api"] });
  const migration = await task("Write the 0009 migration", "In Progress", { labels: ["api"], priority: "high" });
  const claimIndex = await task("Recreate the claim index", "Queued");
  const cli = await task("Add board task dep commands", "Queued", { priority: "medium" });
  const ui = await task("Show blocked cards in the UI", "Backlog", { labels: ["api"] });
  await task("Write the release notes", "Backlog");
  await rpc(state, "update_item", { item: migration, add_dependencies: [schema] });
  await rpc(state, "update_item", { item: claimIndex, add_dependencies: [migration] });
  await rpc(state, "update_item", { item: cli, add_dependencies: [schema, migration, claimIndex] });
  await rpc(state, "update_item", { item: ui, add_dependencies: [schema, cli] });
  await rpc(state, "add_comment", { item: cli, body: "Waiting on the migration and the claim index." });
  const uiNumber = Number(ui.slice(ui.lastIndexOf("#") + 1));

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await expect(target.locator('[data-testid="blocked-badge"]')).toHaveCount(3);
    await target.screenshot({ path: join(output, `board-blocked${suffix}.png`), animations: "disabled" });
    await target.locator(`article.card[data-ref="${cli}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    const section = panel.locator('[data-testid="deps-section"]');
    await expect(section.locator('[data-testid="dep-entry"]')).toHaveCount(3);
    // The UI task depends on this one: adding it here would close a cycle.
    await section.locator('[data-testid="dep-open"]').click();
    await section.locator('[data-testid="dep-input"]').fill(`#${uiNumber}`);
    await section.locator('[data-testid="dep-add"]').click();
    await expect(section.locator('[data-testid="dep-invalid"]')).toBeVisible();
    await target.screenshot({ path: join(output, `item-dependencies${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures a task depending on and blocking tasks of other boards, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const web = uniqueSlug("web");
  const infra = uniqueSlug("infra");
  const docs = uniqueSlug("docs");
  await rpc(state, "create_board", { slug: web, name: "Web app" });
  await rpc(state, "create_board", { slug: infra, name: "Infrastructure" });
  await rpc(state, "create_board", { slug: docs, name: "Documentation" });
  const task = async (board: string, title: string, status: string): Promise<string> =>
    `${board}#${(await createTask(state, board, title, { status })).item.number}`;
  const api = await task(web, "Ship the billing API", "In Progress");
  const schema = await task(web, "Design the invoice schema", "Done");
  const cluster = await task(infra, "Provision the billing database", "Queued");
  const secrets = await task(infra, "Rotate the payment provider keys", "Done");
  const ui = await task(web, "Show invoices in the dashboard", "Backlog");
  const guide = await task(docs, "Write the billing API guide", "Backlog");
  await rpc(state, "update_item", { item: api, add_dependencies: [schema, cluster, secrets] });
  await rpc(state, "update_item", { item: ui, add_dependencies: [api] });
  await rpc(state, "update_item", { item: guide, add_dependencies: [api] });
  const apiNumber = Number(api.slice(api.lastIndexOf("#") + 1));

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, web);
    await target.locator(`article.card[data-ref="${api}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-item", String(apiNumber));
    await expect(panel).toHaveAttribute("data-loaded", "true");
    const section = panel.locator('[data-testid="deps-section"]');
    await expect(section.locator('[data-testid="dep-entry"]')).toHaveCount(3);
    await expect(section.locator('[data-testid="blocks-entry"]')).toHaveCount(2);
    await section.locator('[data-testid="dep-open"]').click();
    await section.locator('[data-testid="dep-input"]').fill(`${infra}#9`);
    await section.scrollIntoViewIfNeeded();
    await target.screenshot({ path: join(output, `item-cross-board-deps${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures the panel's subscribers with their levels and the level history, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const orchestrator = await newAgent(state, "lv-orchestrator", "agent", "Orchestrator");
  const reviewer = await newAgent(state, "lv-reviewer", "human", "Rae Reviewer");
  const builder = await newAgent(state, "lv-builder", "agent", "Builder");
  const board = uniqueSlug("ui-levels");
  await rpc(state, "create_board", { slug: board, name: "Release 2.3", instructions: INSTRUCTIONS });
  for (const agent of [orchestrator, reviewer, builder]) await joinBoard(state, board, agent);
  const task = await createTask(state, board, "Ship subscription levels", { status: "In Progress", owner: builder.agent.name, priority: "high" });
  const ref = `${board}#${task.item.number}`;
  await rpc(state, "add_subscribers", { item: ref, agents: [orchestrator.agent.name] });
  await rpc(state, "add_subscribers", { item: ref, agents: [reviewer.agent.name], level: "all" });
  await rpc(state, "add_subscribers", { item: ref, agents: [state.agent.name], level: "none" });
  await rpc(state, "set_subscription_level", { item: ref, level: "status" }, orchestrator);
  await rpc(state, "set_subscription_level", { item: ref, agent: state.agent.name, level: "all" });
  await rpc(state, "add_comment", { item: ref, body: "Progress: the migration is in.", kind: "progress" }, builder);

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await target.locator(`article.card[data-ref="${ref}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await expect(panel.locator(`[data-testid="subscriber-chip"][data-agent="${reviewer.agent.id}"]`)).toHaveAttribute("data-level", "all");
    await expect(panel.locator(`[data-testid="subscriber-chip"][data-agent="${state.agent.id}"]`)).toHaveAttribute("data-level", "all");
    await panel.getByTestId("subscribe-level").focus();
    await panel.getByTestId("subscribe-level").press("Enter");
    await expect(target.getByTestId("subscription-level-menu").getByRole("menuitemradio", { name: "All activity" })).toHaveAttribute("aria-checked", "true");
    await target.screenshot({ path: join(output, `item-subscription-level${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures Waiting on you and the panel's question, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const orchestrator = await newAgent(state, "wt-orchestrator", "agent", "Orchestrator");
  const builder = await newAgent(state, "wt-builder", "agent", "Builder");
  const board = uniqueSlug("ui-waiting");
  const docs = uniqueSlug("ui-waiting-docs");
  await rpc(state, "create_board", { slug: board, name: "Release 2.4", instructions: INSTRUCTIONS });
  await rpc(state, "create_board", { slug: docs, name: "Docs site" });
  for (const b of [board, docs]) for (const agent of [orchestrator, builder]) await joinBoard(state, b, agent);
  const task = async (b: string, title: string, status: string, owner?: string): Promise<string> =>
    `${b}#${(await createTask(state, b, title, { status, ...(owner ? { owner } : {}) })).item.number}`;
  const schema = await task(board, "Choose the storage engine", "In Progress", builder.agent.name);
  const rollout = await task(board, "Plan the rollout window", "Queued", orchestrator.agent.name);
  const notes = await task(docs, "Release notes wording", "In Review", builder.agent.name);
  await task(board, "Write the migration guide", "Backlog");
  const waitingOnBot = await task(board, "Confirm the API freeze", "Queued");
  await rpc(state, "set_waiting", { item: schema, agent: state.agent.name, question: "Postgres or SQLite for the single-node build? SQLite keeps it one file." }, builder);
  await rpc(state, "set_waiting", { item: rollout, agent: state.agent.name, question: "Is Thursday 14:00 UTC still the window?" }, orchestrator);
  await rpc(state, "set_waiting", { item: notes, agent: state.agent.name, question: "Should the notes mention the removed --legacy flag?" }, builder);
  await rpc(state, "set_waiting", { item: waitingOnBot, agent: builder.agent.name, question: "Is the API frozen for 2.4? I need it before I update the clients." });
  await rpc(state, "add_comment", { item: schema, body: "Benchmarks are in the PR." }, builder);

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    const toggle = target.locator('[data-testid="waiting-toggle"]');
    // Three waits on the human across two boards (this run's daemon starts empty).
    await expect(toggle).toHaveAttribute("data-count", "3");
    await toggle.click();
    await expect(target.locator(`[data-testid="waiting-entry"][data-ref="${notes}"]`)).toContainText("asked");
    await expect(target.locator(`[data-testid="waiting-entry"][data-ref="${rollout}"]`)).toContainText(`@${orchestrator.agent.name} asked`);
    await target.screenshot({ path: join(output, `waiting-on-you${suffix}.png`), animations: "disabled" });
    await target.locator(`[data-testid="waiting-entry"][data-ref="${schema}"]`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await expect(panel.locator('[data-testid="waiting-section"]')).toContainText(`asked by @${builder.agent.name}`);
    await target.screenshot({ path: join(output, `item-waiting${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

// The "Waiting on you" view: the list and the selected item's panel, after one
// row was answered in the panel (it left the list), light and dark; and one column at 375 px.
test("captures the Waiting on you view, light and dark, and narrow", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(180_000);
  const state = readState();
  const orchestrator = await newAgent(state, "wv-orchestrator", "agent", "Orchestrator");
  const builder = await newAgent(state, "wv-builder", "agent", "Builder");
  const board = uniqueSlug("ui-triage");
  const docs = uniqueSlug("ui-triage-docs");
  await rpc(state, "create_board", { slug: board, name: "Release 2.4" });
  await rpc(state, "create_board", { slug: docs, name: "Docs site" });
  for (const b of [board, docs]) for (const agent of [orchestrator, builder]) await joinBoard(state, b, agent);
  const engine = [{ id: "engine", header: "Engine", question: "Which storage engine for the single-node build?", options: [{ label: "SQLite", description: "One file" }, { label: "Postgres" }], recommended: 0 }];
  /** A fresh human with six waits across two boards (a viewer per capture: answering one consumes it). */
  const viewerWithWaits = async (name: string) => {
    const viewer = await newAgent(state, name, "human");
    for (const b of [board, docs]) await joinBoard(state, b, viewer);
    const asks: Array<[string, string, typeof orchestrator, boolean]> = [
      [docs, "Release notes: mention the removed --legacy flag?", builder, false],
      [board, "Plan the rollout window", orchestrator, false],
      [board, "Choose the storage engine", builder, true],
      [docs, "Move the API reference under Guides", orchestrator, false],
      [board, "Confirm the API freeze for 2.4", orchestrator, true],
      [board, "Rotate the staging certificates", builder, false],
    ];
    for (const [b, title, asker, structured] of asks) {
      const created = await createTask(state, b, title, { status: "In Progress", description: "The owner asks before the release branch is cut.\n\n- Check the **migration** notes\n- Update the changelog" });
      const ref = `${b}#${created.item.number}`;
      await rpc(state, "set_waiting", { item: ref, agent: viewer.agent.name, question: structured ? "One question" : `${title}: yes or no?`, ...(structured ? { questions: engine } : {}) }, asker);
    }
    return viewer;
  };
  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    const viewer = await viewerWithWaits(`wv-viewer${suffix}`);
    await authorize(target, state, viewer);
    await target.goto(`${state.httpUrl}/#/waiting`);
    const rows = target.locator('[data-testid="waiting-row"]');
    await expect(rows).toHaveCount(6);
    // Answer the second row's question in the panel: it stays marked, and the next one opens.
    await rows.nth(1).click();
    const panel = target.locator('[data-testid="waiting-pane"] [data-testid="item-panel"]');
    const form = panel.locator('[data-testid="waiting-questions-form"]');
    await form.getByLabel("SQLite").check();
    await form.locator('[data-testid="question-form-submit"]').click();
    await expect(rows.nth(1)).toHaveAttribute("data-mark", "Answered");
    await expect(rows.nth(2)).toHaveAttribute("aria-selected", "true");
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await expect(panel.locator('[data-testid="waiting-section"]')).toBeVisible();
    await target.screenshot({ path: join(output, `waiting-view${suffix}.png`), animations: "disabled" });
  };
  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
  // Narrow: the list alone, then the selected item over the whole page.
  const narrowContext = await browser.newContext({ viewport: { width: 375, height: 812 } });
  try {
    const narrow = await narrowContext.newPage();
    await authorize(narrow, state, await viewerWithWaits("wv-viewer-narrow"));
    await narrow.goto(`${state.httpUrl}/#/waiting`);
    const rows = narrow.locator('[data-testid="waiting-row"]');
    await expect(rows).toHaveCount(6);
    await expect(narrow.locator('[data-testid="waiting-pane"]')).toBeHidden();
    await narrow.screenshot({ path: join(output, "waiting-view-narrow.png"), animations: "disabled" });
    await rows.nth(2).click();
    await expect(narrow.locator('[data-testid="item-panel"]')).toHaveAttribute("data-loaded", "true");
    await expect(narrow.locator('[data-testid="waiting-rows"]')).toBeHidden();
    await narrow.screenshot({ path: join(output, "waiting-view-narrow-item.png"), animations: "disabled" });
  } finally {
    await narrowContext.close();
  }
});

test("captures the panel's attachments with a preview and comment chips, and the card count, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const builder = await newAgent(state, "files-builder", "agent", "Builder");
  const board = uniqueSlug("ui-files");
  await rpc(state, "create_board", { slug: board, name: "Release 2.3", instructions: INSTRUCTIONS });
  await joinBoard(state, board, builder);
  const item = await createTask(state, board, "Redesign the release dashboard", { status: "In Progress", owner: builder.agent.name, priority: "high" });
  const ref = `${board}#${item.item.number}`;
  await createTask(state, board, "Export the audit log", { status: "Queued" });
  // A real PNG for the preview: a crop of the board itself.
  await page.setViewportSize({ width: 1600, height: 1000 });
  await openBoard(page, state, board);
  const png = await page.screenshot({ clip: { x: 0, y: 0, width: 640, height: 360 } });
  await upload(state, { item: ref, name: "dashboard-mockup.png", type: "image/png" }, png, builder);
  await upload(state, { item: ref, name: "metrics.json", type: "application/json" }, Buffer.from(JSON.stringify({ p50: 120, p99: 840 })), builder);
  await upload(state, { item: ref, name: "release-notes.txt", type: "text/plain" }, Buffer.from("Dashboard v2\n".repeat(400)));
  const comment = await rpc(state, "add_comment", { item: ref, body: "First pass of the mockup and the raw numbers attached." }, builder);
  await upload(state, { item: ref, name: "latency-before.png", type: "image/png", comment: comment.comment.id }, png, builder);
  await upload(state, { item: ref, name: "load-test.log", type: "text/plain", comment: comment.comment.id }, Buffer.from("ok\n".repeat(2000)), builder);

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await expect(target.locator(`article.card[data-ref="${ref}"] [data-attachments="5"]`)).toBeVisible();
    await target.locator(`article.card[data-ref="${ref}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    const section = panel.locator('[data-testid="attachments-section"]');
    await expect(section.locator('[data-testid="attachment"]')).toHaveCount(5);
    await section.scrollIntoViewIfNeeded();
    await target.screenshot({ path: join(output, `item-attachments${suffix}.png`), animations: "disabled" });
    // The preview: an image, then the markdown notes, then closed again.
    await section.locator('[data-testid="attachment"][data-name="dashboard-mockup.png"] [data-testid="attachment-open"]').click();
    const preview = target.locator('[data-testid="attachment-preview"]');
    await expect.poll(() => preview.locator('[data-testid="preview-image"]').evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth > 0)).toBe(true);
    await target.screenshot({ path: join(output, `item-attachment-preview${suffix}.png`), animations: "disabled" });
    await target.keyboard.press("Escape");
    await expect(preview).toHaveCount(0);
    const chips = panel.locator('[data-testid="comment"] [data-testid="attachment-chip"]');
    await expect(chips).toHaveCount(2);
    await panel.locator('[data-testid="comment-text"]').fill("Updated numbers after the cache fix.");
    await panel.locator('[data-testid="comment-attach-input"]').setInputFiles([{ name: "latency-after.png", mimeType: "image/png", buffer: png }]);
    await panel.locator('[data-testid="comment-form"]').scrollIntoViewIfNeeded();
    await target.screenshot({ path: join(output, `item-comment-files${suffix}.png`), animations: "disabled" });
  };

  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures CSV tables, Find, Source and a malformed file", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  const state = readState();
  const board = await createBoard(state, "csv-shots");
  const task = await createTask(state, board, "Review the release timings", { status: "In Progress" });
  const item = `${board}#${task.item.number}`;
  const rows = Array.from({ length: 160 }, (_, index) =>
    `${index + 1},${index === 93 ? "Retry" : "Complete"},${["Build", "Test", "Publish"][index % 3]},${24 + index % 13}`);
  await upload(state, { item, name: "timings.csv", type: "text/csv" }, Buffer.from(["Run,Status,Stage,Seconds", ...rows].join("\n")));
  await upload(state, { item, name: "draft.csv", type: "text/csv" }, Buffer.from("Run,Status,Stage,Seconds\n1,Complete,Build,27\n2,Complete,Test"));
  await upload(state, { item, name: "links.csv", type: "text/csv" }, Buffer.from(`Run,Report\n1,${state.httpUrl}/#token=example`));
  const capture = async (target: Page, name: string) => target.screenshot({ path: join(output, `csv-${name}.png`), animations: "disabled" });
  const table = async (target: Page, name: string) => {
    await target.setViewportSize({ width: 1600, height: 1000 });
    await openBoard(target, state, board);
    await target.locator(`article.card[data-ref="${item}"] .card-title`).click();
    await target.getByTestId("attachment-open").filter({ hasText: "timings.csv" }).click();
    await expect(target.getByTestId("preview-body").getByRole("table")).toBeVisible();
    if (target === page) await capture(target, "default");
    await target.getByRole("searchbox", { name: "Find in CSV" }).fill("retry");
    await expect(target.getByRole("cell", { name: "Retry" })).toBeInViewport();
    await capture(target, name);
  };
  await table(page, "table");
  const dark = await browser.newContext({ colorScheme: "dark" });
  try {
    await table(await dark.newPage(), "table-dark");
  } finally {
    await dark.close();
  }
  await page.setViewportSize({ width: 720, height: 980 });
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-split", "stack");
  await expect(page.getByRole("cell", { name: "Retry" })).toBeInViewport();
  await capture(page, "narrow");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole("cell", { name: "Retry" })).toBeInViewport();
  await capture(page, "phone");
  await page.setViewportSize({ width: 1600, height: 1000 });
  await page.getByTestId("preview-body").getByRole("button", { name: "Source" }).click();
  await expect(page.getByTestId("preview-text")).toBeVisible();
  await capture(page, "source");
  await page.getByTestId("attachment-open").filter({ hasText: "draft.csv" }).click();
  await expect(page.getByTestId("preview-body").getByRole("status")).toContainText("Row 3");
  await capture(page, "invalid");
  await page.getByTestId("attachment-open").filter({ hasText: "links.csv" }).click();
  await expect(page.getByTestId("preview-body").getByRole("status")).toHaveText("Shown as source, because this file contains a hidden value.");
  await capture(page, "hidden");
});

test("captures the rich comment input's typeahead and a member chip, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const builder = await newAgent(state, "chip-builder", "agent", "Builder");
  const reviewer = await newAgent(state, "chip-reviewer", "human", "Riley Chen");
  const board = uniqueSlug("ui-mentions");
  await rpc(state, "create_board", { slug: board, name: "Release 2.5", instructions: INSTRUCTIONS });
  for (const agent of [builder, reviewer]) await joinBoard(state, board, agent);
  const item = await createTask(state, board, "Cut the release branch", { status: "In Review", owner: builder.agent.name });
  const ref = `${board}#${item.item.number}`;
  // The item waits on the builder: its chip carries the "waiting" flag.
  await rpc(state, "set_waiting", { item: ref, agent: builder.agent.name, question: "Is the changelog final?" });

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, board);
    await target.locator(`article.card[data-ref="${ref}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    const box = panel.locator('[data-testid="comment-text"]');
    await box.click();
    await box.pressSequentially("Looks good. ");
    await box.pressSequentially("@chip-");
    await expect(panel.locator('[data-testid="mention-option"]')).toHaveCount(2);
    await panel.locator('[data-testid="comment-form"]').scrollIntoViewIfNeeded();
    await target.screenshot({ path: join(output, `item-comment-mention-menu${suffix}.png`), animations: "disabled" });
    await box.press("Enter");
    await box.pressSequentially("please confirm the changelog, and ");
    await box.pressSequentially("@chip-r");
    await box.press("Tab");
    await box.pressSequentially("can sign off.");
    await expect(box.locator('[data-testid="mention-chip"]')).toHaveCount(2);
    await target.screenshot({ path: join(output, `item-comment-mention${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

test("captures the Move to board dialog with its preview, light and dark", async ({ page, browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const builder = await newAgent(state, "mv-builder", "agent", "Builder");
  const intake = uniqueSlug("intake");
  const web = uniqueSlug("web");
  await rpc(state, "create_board", { slug: intake, name: "Intake" });
  await rpc(state, "create_board", { slug: web, name: "Web app" });
  await joinBoard(state, intake, builder);
  const webId = ((await rpc(state, "get_board", { board: web })) as { board: { id: string } }).board.id;
  for (const name of ["bug", "ui"]) await rpc(state, "create_label", { board: web, name });
  await createTask(state, web, "Show invoices in the dashboard", { status: "In Progress" });
  const project = await rpc(state, "create_item", { board: intake, kind: "project", title: "Customer reports" });
  const task = await createTask(state, intake, "Invoice totals round the wrong way", {
    status: "In Progress",
    labels: ["bug", "ui", "triage"],
    create_missing: true,
    project: project.item.id,
    owner: builder.agent.id,
    priority: "high",
  });
  const number = task.item.number as number;

  const capture = async (target: typeof page, suffix: string): Promise<void> => {
    await openBoard(target, state, intake);
    await target.locator(`article.card[data-ref="${intake}#${number}"] .card-title`).click();
    const panel = target.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true");
    await panel.locator('[data-testid="item-board"]').click();
    const dialog = target.locator('[data-testid="move-board"]');
    await dialog.locator('[data-testid="move-board-target"]').click();
    await target.locator(`.ui-menu-row[data-row-id="${webId}"]`).click();
    await expect(dialog).toHaveAttribute("data-ready", "true");
    await expect(dialog.locator('[data-testid="move-board-labels-dropped"]')).toContainText("triage");
    await expect(dialog.locator('[data-testid="move-board-joins"]')).toBeVisible();
    await dialog.locator('[data-testid="move-board-message"]').fill("Belongs to the web app's billing work.");
    await target.screenshot({ path: join(output, `item-move-board${suffix}.png`), animations: "disabled" });
  };

  await page.setViewportSize({ width: 1600, height: 1000 });
  await capture(page, "");
  const darkContext = await browser.newContext({ viewport: { width: 1600, height: 1000 }, colorScheme: "dark" });
  try {
    await capture(await darkContext.newPage(), "-dark");
  } finally {
    await darkContext.close();
  }
});

// The primitives' catalogue (`src/ui/catalogue/`, built into `dist-catalogue/` by
// scripts/ui-screenshots.sh): served through a route, since Chromium refuses module
// scripts from file://.
test("captures the primitives' catalogue and its open menus, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  const dist = join(process.cwd(), "../crates/board-ui/web/dist-catalogue");
  if (!existsSync(join(dist, "catalogue.html"))) throw new Error(`Build the catalogue first: ${dist}`);
  const types: Record<string, string> = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
  for (const scheme of ["light", "dark"] as const) {
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, colorScheme: scheme });
    try {
      const page = await context.newPage();
      await page.route("http://catalogue.test/**", (route) => {
        const path = join(dist, new URL(route.request().url()).pathname);
        return existsSync(path) ? route.fulfill({ body: readFileSync(path), contentType: types[extname(path)] ?? "application/octet-stream" }) : route.fulfill({ status: 404 });
      });
      await page.goto("http://catalogue.test/catalogue.html");
      await expect(page.locator('[data-testid="catalogue"]')).toBeVisible();
      await expect(page.locator('[data-testid="cat-menu-error"] .ui-menu-state[data-state="error"]')).toBeVisible();
      const suffix = scheme === "dark" ? "-dark" : "";
      await page.screenshot({ path: join(output, `ui-catalogue${suffix}.png`), fullPage: true, animations: "disabled" });
      // An open menu with a submenu, from the keyboard.
      await page.locator('[data-testid="cat-actions-trigger"]').focus();
      await page.keyboard.press("Enter");
      await page.keyboard.press("ArrowDown");
      await page.keyboard.press("ArrowRight");
      await expect(page.locator('.ui-popover [role="menu"][aria-label="Status"]')).toBeVisible();
      await page.locator('[data-testid="cat-menus"]').scrollIntoViewIfNeeded();
      await page.screenshot({ path: join(output, `ui-menu${suffix}.png`), animations: "disabled" });
      await page.keyboard.press("Escape");
      await page.keyboard.press("Escape");
      // The confirmation dialog.
      await page.locator('[data-testid="cat-confirm-open"]').click();
      await expect(page.locator('[data-testid="cat-confirm"]')).toBeVisible();
      await page.screenshot({ path: join(output, `ui-confirm${suffix}.png`), animations: "disabled" });
    } finally {
      await context.close();
    }
  }
});

// Focus visibility (DESIGN.md "Keyboard": focus is always visible), a regression guard
// for the kit: Tab through every stop of the catalogue, light and dark, and require a
// visible indicator at each one. That is an outline, or a box-shadow ring that differs from
// the rest state and has a colour that isn't transparent, or a menu row's wash. A ring must
// also have room inside every clipping ancestor. Each button variant's focused state is
// captured (ui-focus-<variant>.png) on the way.
type FocusStop = { name: string; problem: string | null; variant: string | null };
const focusStop = (): FocusStop | "wrapped" | null => {
  const el = document.activeElement as HTMLElement | null;
  if (el === null || el === document.body) return null;
  if (el.dataset.focusChecked === "1") return "wrapped";
  el.dataset.focusChecked = "1";
  const alpha = (color: string): number => {
    const m = color.match(/rgba?\(([^)]+)\)/);
    if (m === null) return color === "transparent" ? 0 : 1;
    const parts = (m[1] as string).split(/[ ,/]+/).filter(Boolean);
    return parts.length >= 4 ? Number(parts[3]) : 1;
  };
  const focused = getComputedStyle(el);
  const f = { outlineStyle: focused.outlineStyle, outlineWidth: parseFloat(focused.outlineWidth), outlineColor: focused.outlineColor, boxShadow: focused.boxShadow, background: focused.backgroundColor };
  el.blur();
  const rest = getComputedStyle(el);
  const r = { boxShadow: rest.boxShadow, background: rest.backgroundColor };
  el.focus({ focusVisible: true } as FocusOptions);
  const label = (el.getAttribute("aria-label") ?? el.textContent ?? "").trim().slice(0, 24);
  const name = `${el.tagName.toLowerCase()}.${el.className} [${el.getAttribute("role") ?? ""}] "${label}"`;
  const inButtons = el.closest('[data-testid="cat-buttons"]') !== null && el.classList.contains("ui-button") && !(el as HTMLButtonElement).disabled;
  const variant = inButtons && el.dataset.size !== "sm" ? (el.classList.contains("ui-icon-button") ? "icon" : (el.dataset.variant ?? "secondary")) : null;
  const outline = f.outlineStyle !== "none" && f.outlineWidth > 0 && alpha(f.outlineColor) > 0;
  const shadow = f.boxShadow !== "none" && f.boxShadow !== r.boxShadow && (f.boxShadow.match(/rgba?\([^)]+\)/g) ?? []).some((c) => alpha(c) > 0.3);
  const row = /^(menuitem|menuitemcheckbox|menuitemradio|option)$/.test(el.getAttribute("role") ?? "") && (el.dataset.active === "true" || (f.background !== r.background && alpha(f.background) > 0));
  if (!outline && !shadow && !row) return { name, variant, problem: `no indicator: outline ${f.outlineStyle} ${f.outlineWidth}px ${f.outlineColor}; box-shadow ${f.boxShadow} (at rest ${r.boxShadow})` };
  if (shadow) {
    const box = el.getBoundingClientRect();
    for (let a = el.parentElement; a !== null && a !== document.body; a = a.parentElement) {
      const s = getComputedStyle(a);
      if (!/(hidden|auto|scroll|clip)/.test(`${s.overflowX} ${s.overflowY}`)) continue;
      const b = a.getBoundingClientRect();
      const room = Math.min(box.left - b.left, b.right - box.right, box.top - b.top, b.bottom - box.bottom);
      if (room < 2) return { name, variant, problem: `ring clipped by ${a.tagName.toLowerCase()}.${a.className} (${room.toFixed(1)} px of room)` };
    }
  }
  return { name, variant, problem: null };
};

test("every primitive shows a visible focus ring when Tab reaches it, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  const dist = join(process.cwd(), "../crates/board-ui/web/dist-catalogue");
  if (!existsSync(join(dist, "catalogue.html"))) throw new Error(`Build the catalogue first: ${dist}`);
  const types: Record<string, string> = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };
  for (const scheme of ["light", "dark"] as const) {
    const context = await browser.newContext({ viewport: { width: 1280, height: 900 }, colorScheme: scheme });
    try {
      const page = await context.newPage();
      await page.route("http://catalogue.test/**", (route) => {
        const path = join(dist, new URL(route.request().url()).pathname);
        return existsSync(path) ? route.fulfill({ body: readFileSync(path), contentType: types[extname(path)] ?? "application/octet-stream" }) : route.fulfill({ status: 404 });
      });
      await page.goto("http://catalogue.test/catalogue.html");
      await expect(page.locator('[data-testid="catalogue"]')).toBeVisible();
      const suffix = scheme === "dark" ? "-dark" : "";
      const problems: string[] = [];
      const shot = new Set<string>();
      let stops = 0;
      for (let i = 0; i < 300; i += 1) {
        await page.keyboard.press("Tab");
        const stop = await page.evaluate(focusStop);
        if (stop === "wrapped") break;
        if (stop === null) continue;
        stops += 1;
        if (stop.problem !== null) problems.push(`${stop.name}: ${stop.problem}`);
        if (stop.variant !== null && !shot.has(stop.variant)) {
          shot.add(stop.variant);
          await page.locator('[data-testid="cat-buttons"]').screenshot({ path: join(output, `ui-focus-${stop.variant}${suffix}.png`), animations: "disabled" });
        }
      }
      expect(problems, `${scheme}: every Tab stop shows its focus`).toEqual([]);
      expect([...shot].sort()).toEqual(["destructive", "ghost", "ghost-destructive", "icon", "link", "primary", "secondary"]);
      expect(stops).toBeGreaterThan(40);
    } finally {
      await context.close();
    }
  }
});

test("captures the shell, header and cards at 360, 390, 768 and 1280 px, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(240_000);
  const state = readState();
  const asker = await newAgent(state, "shell-asker", "agent", "Asker");
  const board = uniqueSlug("ui-shell-release-coordination");
  await rpc(state, "create_board", { slug: board, name: "Release coordination for the platform migration", instructions: INSTRUCTIONS });
  await joinBoard(state, board, asker);
  // The owner's "Awaiting Approval" column (2026-11-14): a review-category status after In Review.
  await rpc(state, "create_status", { board, kind: "task", name: "Awaiting Approval", category: "review", after: "In Review" });
  await createTask(state, board, "Ship the 2.0 release notes", { status: "Awaiting Approval", priority: "high", owner: asker.agent.name });
  for (const [name, color] of [["release", "#2f9e5b"], ["ui", "#7c5cdb"], ["docs", "#d38a12"]]) await rpc(state, "create_label", { board, name, color });
  const titles = ["Choose the storage engine", "Plan the rollout window", "Update the integration notes", "Verify the accessibility pass", "Prepare the handoff", "Check the release metrics"];
  let first = "";
  for (let i = 0; i < 18; i += 1) {
    const made = await createTask(state, board, titles[i % titles.length]!, {
      status: statuses[i % statuses.length],
      priority: [...priorities, "none"][i % 5],
      owner: i % 3 === 2 ? undefined : asker.agent.name,
      labels: i % 2 === 0 ? ["release", "ui"] : ["docs"],
    });
    if (i === 0) first = `${board}#${made.item.number}`;
  }
  await rpc(state, "set_waiting", { item: first, agent: state.agent.name, question: "Postgres or SQLite?" }, asker);
  await rpc(state, "send_message", { recipients: [state.agent.name], subject: "Deploy window", body: "Thursday at 14:00 UTC." }, asker);

  for (const theme of ["light", "dark"] as const) {
    const suffix = theme === "dark" ? "-dark" : "";
    for (const width of [360, 390, 768, 1280]) {
      const context = await browser.newContext({ viewport: { width, height: 800 }, colorScheme: theme });
      const page = await context.newPage();
      try {
        await openBoard(page, state, board);
        await expect(page.locator("article.card").first()).toBeVisible();
        await page.screenshot({ path: join(output, `shell-board-${width}${suffix}.png`), animations: "disabled" });
        const more = page.locator('[data-testid="topbar-more"]');
        if (width === 390 && (await more.isVisible())) {
          await more.click();
          await expect(page.locator('[data-testid="topbar-more-menu"]')).toBeVisible();
          await page.screenshot({ path: join(output, `shell-more-${width}${suffix}.png`), animations: "disabled" });
          await page.keyboard.press("Escape");
        }
        await page.goto(`${state.httpUrl}/#/unified`);
        await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
        await expect(page.locator("article.card").first()).toBeVisible({ timeout: 10_000 });
        await page.screenshot({ path: join(output, `shell-unified-${width}${suffix}.png`), animations: "disabled" });
        await page.goto(`${state.httpUrl}/#/`);
        await expect(page.locator("header.topbar h1")).toBeVisible();
        await page.screenshot({ path: join(output, `shell-picker-${width}${suffix}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

async function captureItemPage(page: Page, width: number, output: string, name: string, suffix: string) {
  const current = page.getByTestId("left-nav").locator('[aria-current="page"]');
  if (width >= 900) await current.scrollIntoViewIfNeeded();
  await page.screenshot({ path: join(output, `${name}-${width}${suffix}.png`), animations: "disabled" });
  if (width !== 390) return;
  await page.getByTestId("nav-open").click();
  await current.scrollIntoViewIfNeeded();
  await page.screenshot({ path: join(output, `${name}-drawer-${width}${suffix}.png`), animations: "disabled" });
  await page.getByRole("button", { name: "Close navigation" }).click();
}

test("captures the task page, its feed and comment input, and the peek at 360, 390, 768 and 1280 px, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(240_000);
  const state = readState();
  const writer = await newAgent(state, "panel-writer", "agent", "Docs Writer");
  const lead = await newAgent(state, "panel-lead", "human", "Riley Lead");
  const board = uniqueSlug("ui-panel");
  await rpc(state, "create_board", { slug: board, name: "Release 2.0", instructions: INSTRUCTIONS });
  await joinBoard(state, board, writer);
  for (const [name, color] of [["release", "#2f9e5b"], ["docs", "#d38a12"]]) await rpc(state, "create_label", { board, name, color });
  const dep = await createTask(state, board, "Freeze the public API", { status: "Queued" });
  const item = await rpc(state, "create_item", {
    board, kind: "task", title: "Write the 2.0 release notes and the migration guide", status: "Backlog", priority: "high",
    labels: ["release", "docs"], description: "Cover the **config renames** and the `--legacy` flag. Draft: https://example.com/docs/release-notes/2.0/draft",
    owner: writer.agent.name, subscribers: [lead.agent.name],
    links: [{ kind: "pr", target: "https://example.com/pr/412", title: "PR #412: release notes" }, { kind: "branch", target: "docs/release-2.0" }],
  });
  const ref = `${board}#${item.item.number}`;
  await rpc(state, "update_item", { item: ref, add_dependencies: [`${board}#${dep.item.number}`] });
  await rpc(state, "add_comment", { item: ref, body: "Draft is up; the **migration** section still needs examples:\n```\nboard attach get att_01 --output ./release-notes-draft.md\n```" }, writer);
  await rpc(state, "move_item", { item: ref, to: { status: "In Progress" }, message: "Picked up after the freeze." }, writer);
  await rpc(state, "add_comment", { item: ref, body: "Examples added for the config renames.", kind: "progress" }, writer);
  await upload(state, { item: ref, name: "release-notes-draft.md", type: "text/markdown" }, Buffer.from("# Release notes\n"));
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Should the notes mention the removed --legacy flag?" }, writer);

  for (const theme of ["light", "dark"] as const) {
    const suffix = theme === "dark" ? "-dark" : "";
    for (const width of [360, 390, 768, 1280]) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme });
      const page = await context.newPage();
      try {
        await openBoard(page, state, board);
        await page.goto(`${state.httpUrl}/#/b/${board}/i/${item.item.number}`);
        const panel = page.locator('[data-testid="item-panel"]');
        await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
        await expect(panel.locator('[data-testid="comment"]')).toHaveCount(2);
        await captureItemPage(page, width, output, "panel", suffix);
        // The feed and the comment input, scrolled into view.
        await panel.locator('[data-testid="comment-form"]').scrollIntoViewIfNeeded();
        await page.screenshot({ path: join(output, `panel-feed-${width}${suffix}.png`), animations: "disabled" });
        // The same task as the peek: Space on its card, the side panel over the board.
        await panel.focus();
        await page.keyboard.press("Escape");
        await expect(panel).toHaveCount(0);
        await page.locator(`article.card[data-ref="${ref}"]`).focus();
        await page.keyboard.press(" ");
        await expect(panel).toHaveAttribute("data-layout", "peek");
        await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
        await page.screenshot({ path: join(output, `peek-${width}${suffix}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

test("captures the overlays and pickers at 360, 390, 768 and 1280 px, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(300_000);
  const state = readState();
  const board = uniqueSlug("ui-overlays");
  const other = uniqueSlug("ui-overlays-ops");
  await rpc(state, "create_board", { slug: board, name: "Release 2.0" });
  await rpc(state, "create_board", { slug: other, name: "Ops" });
  await createTask(state, board, "Write the Orion release notes", { status: "Queued" });
  await createTask(state, board, "Orion migration guide", { status: "In Progress" });
  await createTask(state, other, "Orion rollout checklist", { status: "Queued" });
  const item = await createTask(state, board, "Coordinate the launch", { status: "Backlog", priority: "high" });
  const n = item.item.number;

  for (const theme of ["light", "dark"] as const) {
    const suffix = theme === "dark" ? "-dark" : "";
    for (const width of [360, 390, 768, 1280]) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme });
      const page = await context.newPage();
      try {
        // The create form.
        await openBoard(page, state, board);
        await page.locator('[data-testid="new-item"]').click();
        await expect(page.locator('[data-testid="create-item"]')).toBeVisible();
        await page.screenshot({ path: join(output, `overlay-create-${width}${suffix}.png`), animations: "disabled" });
        await page.keyboard.press("Escape");
        // The dependency picker with a title search.
        await page.goto(`${state.httpUrl}/#/b/${board}/i/${n}`);
        const panel = page.locator('[data-testid="item-panel"]');
        await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
        await pickItemAction(page, "action-deps");
        const field = panel.locator('[data-testid="dep-input"]');
        await field.scrollIntoViewIfNeeded();
        await field.click();
        await field.pressSequentially("orion");
        // Screenshots only (this script is not part of CI): the list answers a moment after the typing, and the shot needs it drawn.
        await page.waitForTimeout(PICKER_ANSWER_MS);
        await page.screenshot({ path: join(output, `overlay-dep-picker-${width}${suffix}.png`), animations: "disabled" });
        await page.keyboard.press("Escape");
        // Mark as duplicate of….
        await pickItemAction(page, "action-duplicate");
        await expect(panel.locator('[data-testid="mark-form"]')).toBeVisible();
        await page.screenshot({ path: join(output, `overlay-mark-duplicate-${width}${suffix}.png`), animations: "disabled" });
        // Move to board.
        await panel.locator('[data-testid="item-board"]').click();
        await expect(page.locator('[data-testid="move-board"]')).toBeVisible();
        await page.screenshot({ path: join(output, `overlay-move-board-${width}${suffix}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

test("captures what a card click opens (the page, 1440 and 390 px) and what Space opens (the side panel, 1440 px), light", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const board = uniqueSlug("open");
  await rpc(state, "create_board", { slug: board, name: "Open" });
  const opened = await createTask(state, board, "Update the onboarding flow", {
    status: "In Progress", priority: "high", labels: ["design"], create_missing: true,
  });
  await rpc(state, "update_item", { item: `${board}#${opened.item.number}`, description: "Shorten the first run to three screens and add a skip link." });
  for (const [title, status] of [["Draft the store listing", "Backlog"], ["Fix the login timeout", "Queued"], ["Review the payment sheet", "In Review"], ["Run the smoke tests", "Done"]]) {
    await createTask(state, board, title, { status });
  }
  const ref = `${board}#${opened.item.number}`;
  const card = (page: Page) => page.locator(`article.card[data-ref="${ref}"]`);
  const panel = (page: Page) => page.locator('[data-testid="item-panel"]');

  for (const width of [1440, 390]) {
    const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: "light" });
    const page = await context.newPage();
    try {
      await openBoard(page, state, board);
      // A click opens the full page.
      await card(page).click();
      await expect(panel(page)).toHaveAttribute("data-layout", "page");
      await expect(panel(page)).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
      await page.screenshot({ path: join(output, `open-click-${width}.png`), animations: "disabled" });
      if (width !== 1440) continue;
      // Space on a focused card opens the side panel, with its expand icon.
      await panel(page).focus();
      await page.keyboard.press("Escape");
      await expect(panel(page)).toHaveCount(0);
      await card(page).focus();
      await page.keyboard.press(" ");
      await expect(panel(page)).toHaveAttribute("data-layout", "peek");
      await expect(panel(page)).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
      await expect(page.locator('[data-testid="item-expand"]')).toBeVisible();
      await page.screenshot({ path: join(output, "open-peek-1440.png"), animations: "disabled" });
    } finally {
      await context.close();
    }
  }
});

test("captures the project page's Overview, Activity and Tasks at 1440 and 390 px, light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(240_000);
  const state = readState();
  // This run has its own daemon, so plain agent names are free.
  const owners = [await registerAgent(state.socket, "ada", "agent"), await registerAgent(state.socket, "kai", "agent"), await registerAgent(state.socket, "lin", "agent")];
  const board = uniqueSlug("launch");
  await rpc(state, "create_board", { slug: board, name: "Launch" });
  const { project } = await seedProject(state, board, owners);
  const DAY = 86_400_000;
  const start = Date.now() - 21 * DAY;

  for (const theme of ["light", "dark"] as const) {
    const suffix = theme === "dark" ? "-dark" : "";
    for (const width of [1440, 390]) {
      const context = await browser.newContext({ viewport: { width, height: 900 }, colorScheme: theme });
      const page = await context.newPage();
      // FOR THE CAPTURES ONLY: the daemon cannot backdate, so every task above was made just now and the
      // burndown would be a step. The browser's replies are shifted instead: the project starts three weeks
      // ago, the tasks are created over its first 12 days and the done ones completed 4 to 9 days later.
      // The committed test (tests/project-page.spec.ts) shifts nothing.
      await page.route("**/api/v1/rpc", async (route) => {
        const body = route.request().postDataJSON() as { method?: string; params?: { project?: string } } | null;
        if (body?.method !== "get_item" && !(body?.method === "list_items" && body.params?.project)) return route.continue();
        const response = await route.fetch();
        const json = (await response.json()) as { result?: { item?: { kind: string; created_at: number }; items?: Array<{ created_at: number; completed_at?: number }> } };
        if (json.result?.item?.kind === "project") json.result.item.created_at = start;
        json.result?.items?.forEach((card, i) => {
          card.created_at = start + (i % 12) * DAY;
          if (card.completed_at !== undefined) card.completed_at = card.created_at + (4 + (i % 6)) * DAY;
        });
        await route.fulfill({ response, json });
      });
      try {
        await openBoard(page, state, board, undefined, "project");
        await page.goto(`${state.httpUrl}/#/b/${board}/projects/i/${project.item.number}`);
        const projectPage = page.locator('[data-testid="project-page"]');
        await expect(projectPage).toHaveAttribute("data-tab", "overview", { timeout: 15_000 });
        await expect(page.locator('[data-testid="burndown"]')).toBeVisible();
        await captureItemPage(page, width, output, "project-overview", suffix);
        await page.getByRole("tab", { name: "Activity" }).click();
        await expect(page.locator('[data-testid="project-activity"]')).toHaveAttribute("data-loaded", "true");
        await page.screenshot({ path: join(output, `project-activity-${width}${suffix}.png`), animations: "disabled" });
        await page.getByRole("tab", { name: "Tasks" }).click();
        await expect(page.locator('[data-testid="project-tasks"] [data-testid="grouped-row"]').first()).toBeVisible();
        await page.screenshot({ path: join(output, `project-tasks-${width}${suffix}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});

test("captures the persistent rail and navigation drawer in light and dark", async ({ browser }) => {
  const output = process.env.UI_SHOTS_DIR;
  if (!output || !output.startsWith("/")) throw new Error("UI_SHOTS_DIR must be an absolute output directory.");
  mkdirSync(output, { recursive: true });
  test.setTimeout(120_000);
  const state = readState();
  const board = uniqueSlug("ui-nav");
  await rpc(state, "create_board", { slug: board, name: "Release 2.1" });
  await rpc(state, "create_board", { slug: uniqueSlug("ui-nav-docs"), name: "Docs site" });
  for (const title of ["Paginate the search endpoint", "Cache board views", "Release notes for 2.1"]) await createTask(state, board, title);
  for (const scheme of ["light", "dark"] as const) {
    const suffix = scheme === "dark" ? "-dark" : "";
    for (const width of [1440, 390]) {
      const context = await browser.newContext({ viewport: { width, height: width > 600 ? 900 : 844 }, colorScheme: scheme, reducedMotion: "reduce" });
      try {
        const page = await context.newPage();
        await openBoard(page, state, board);
        const drawer = width < 900;
        if (drawer) await page.getByTestId("nav-open").click();
        const nav = page.getByTestId("left-nav");
        const row = nav.locator(`[data-testid="nav-board"][data-slug="${board}"]`);
        const tasks = row.locator("..").getByRole("link", { name: "Tasks", exact: true });
        await expect(nav.getByRole("link", { name: "My tasks", exact: true }).locator("svg")).toBeVisible();
        await expect(tasks.locator("svg")).toBeVisible();
        await tasks.scrollIntoViewIfNeeded();
        const mode = drawer ? "drawer" : "docked";
        await page.screenshot({ path: join(output, `left-nav-${mode}-${width}${suffix}.png`), animations: "disabled" });
      } finally {
        await context.close();
      }
    }
  }
});
