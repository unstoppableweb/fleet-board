import { type Locator, type Page, type Request } from "@playwright/test";
import { test, expect } from "../backstop";
import { gzipSync } from "node:zlib";
import { pickItemAction, authorize, boardUrl, column, createBoard, createProjectItem, createTask, dragCard, frames, getItem, holdBoardStream, joinBoard, moveItem, newAgent, openBoard, openFeedGroups, readState, rpc, uniqueSlug, upload, type E2EState } from "../helpers";
import { adminRpc, registerAgent, SEED, unixAgentRpc, type Credential } from "../rpc";

/** The seeded board (read only): e2e#4 is the queued task with an owner, a subscriber, labels and a project. */
const SEED_REF = { board: SEED.board, queued: `${SEED.board}#4`, builder: SEED.builder, reviewer: SEED.reviewer };

/** The actor card's close delay (HOVER_CLOSE_MS in ActorTag.tsx): a card under the pointer must stay open for longer than this. */
const ACTOR_CARD_CLOSE_MS = 150;

// The item detail panel (`#/b/<slug>/i/<n>`), the drop-message prompt, the
// instructions editor and inbox links to items. Tests that write make their
// own board; other agents act over RPC with their own tokens.

const itemPanel = (page: Page) => page.locator('[data-testid="item-panel"]');

/** Opens a board with an item's detail panel, by its address. */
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

async function history(state: E2EState, item: string): Promise<Array<{ kind: string; data: Record<string, unknown> }>> {
  return ((await rpc(state, "item_history", { item, limit: 500 })) as { items: Array<{ kind: string; data: Record<string, unknown> }> }).items;
}

test("clicking a card opens its detail panel at an addressable route; Close and Escape close it", async ({ page }) => {
  const state = readState();
  await openBoard(page, state, SEED_REF.board);
  await page.locator(`article.card[data-ref="${SEED_REF.queued}"]`).click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  await expect(page).toHaveURL(new RegExp(`#/b/${SEED_REF.board}/i/4$`));
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText("Queued UI task");
  await expect(itemPanel(page).locator('[data-testid="item-ref"]')).toHaveText(SEED_REF.queued);
  await expect(itemPanel(page).locator('[data-testid="item-status"]')).toHaveText("Queued");
  await expect(itemPanel(page).getByTestId("item-priority")).toHaveAccessibleName("Priority: High");
  await expect(itemPanel(page).locator('[data-testid="item-labels"] .label')).toHaveText(["bug", "ui"]);
  await expect(itemPanel(page).getByTestId("project-edit")).toHaveText("Release 1.0");
  await expect(itemPanel(page).getByTestId("owner-picker")).toHaveAccessibleName(`Owner: @${SEED_REF.builder}`);
  await expect(itemPanel(page).locator('[data-testid="subscriber-chip"]')).toHaveCount(1);
  await expect(itemPanel(page).locator('[data-testid="subscriber-chip"]')).toContainText(SEED_REF.reviewer);
  await expect(itemPanel(page).locator('[data-testid="history-entry"]').first()).toHaveAttribute("data-kind", "item_created");

  await itemPanel(page).locator('[data-testid="item-close"]').click();
  await expect(itemPanel(page)).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/b/${SEED_REF.board}$`));

  // Keyboard: Enter on a focused card opens it, Escape closes it.
  await page.locator(`article.card[data-ref="${SEED_REF.queued}"]`).focus();
  await page.keyboard.press("Enter");
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  await page.keyboard.press("Escape");
  await expect(itemPanel(page)).toHaveCount(0);
});

test("the description edits inline with if_version, and a stale edit conflicts cleanly", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "desc");
  const other = await newAgent(state, "desc-editor");
  await joinBoard(state, board, other);
  const created = await rpc(state, "create_item", { board, kind: "task", title: "Describe me", description: "First *version*." });
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  await expect(panel.locator('[data-testid="item-description"] em')).toHaveText("version");

  // A plain edit.
  await panel.locator('[data-testid="description-edit"]').click();
  await panel.locator('[data-testid="description-editor"]').fill("## Plan\n\n- **one**\n- two");
  await panel.locator('[data-testid="description-save"]').click();
  await expect(panel.locator('[data-testid="item-description"] h4')).toHaveText("Plan");
  await expect(panel.locator('[data-testid="item-description"] li strong')).toHaveText("one");
  expect((await rpc(state, "get_item", { item: ref })).item.description).toBe("## Plan\n\n- **one**\n- two");

  // A stale edit: someone else saves while the editor is open.
  await panel.locator('[data-testid="description-edit"]').click();
  await panel.locator('[data-testid="description-editor"]').fill("My draft");
  await rpc(state, "update_item", { item: ref, description: "Their **newer** text" }, other);
  await panel.locator('[data-testid="description-save"]').click();
  const conflict = panel.locator('[data-testid="description-conflict"]');
  await expect(conflict).toBeVisible();
  await expect(conflict.locator('[data-testid="description-theirs"] strong')).toHaveText("newer");
  await expect(panel.locator('[data-testid="description-editor"]')).toHaveValue("My draft");
  expect((await rpc(state, "get_item", { item: ref })).item.description).toBe("Their **newer** text");

  // Saving again, having seen their text, replaces it.
  await panel.locator('[data-testid="description-save"]').click();
  await expect(panel.locator('[data-testid="item-description"]')).toHaveText("My draft");
  await expect(conflict).toHaveCount(0);
  expect((await rpc(state, "get_item", { item: ref })).item.description).toBe("My draft");
});

test("fields: add, edit and remove in the panel with update_item, values as text; a reload shows the result", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "fields");
  const created = await rpc(state, "create_item", { board, kind: "task", title: "Launch metadata", fields: { brief: "docs/brief.md" } });
  const item = created.item.id as string;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const section = panel.locator('[data-testid="fields-section"]');
  const entry = (key: string) => section.locator(`[data-testid="field-entry"][data-key="${key}"]`);
  await expect(entry("brief").locator('[data-testid="field-value"]')).toHaveText("docs/brief.md");

  // A key the core refuses is caught before sending.
  await section.locator('[data-testid="field-add"]').click();
  await section.locator('[data-testid="field-key-input"]').fill("Bad Key");
  await section.locator('[data-testid="field-value-input"]').fill("x");
  await section.locator('[data-testid="field-save-new"]').click();
  await expect(section.locator('[data-testid="field-invalid"]')).toContainText("Keys are lowercase");

  // Add: the value is untrusted text, never markup.
  const value = "ses_abc <b>bold</b>";
  await section.locator('[data-testid="field-key-input"]').fill("fleet.session");
  await section.locator('[data-testid="field-value-input"]').fill(value);
  await section.locator('[data-testid="field-save-new"]').click();
  await expect(entry("fleet.session").locator('[data-testid="field-value"]')).toHaveText(value);
  await expect(section.locator("b")).toHaveCount(0);
  await expect(section.locator('[data-testid="fields-count"]')).toHaveText("2");

  // Edit.
  await entry("brief").getByTestId("field-edit").focus();
  await entry("brief").getByTestId("field-edit").press("Enter");
  const draft = entry("brief").getByTestId("field-edit-value");
  await draft.fill("docs/brief-2.md");
  for (const ime of [{ isComposing: true }, { keyCode: 229 }]) {
    const allowed = await draft.evaluate((el, ime) => el.dispatchEvent(
      new KeyboardEvent("keydown", { key: "Escape", ...ime, bubbles: true, cancelable: true }),
    ), ime);
    expect(allowed).toBe(true);
    await expect(draft).toHaveValue("docs/brief-2.md");
  }
  await entry("brief").locator('[data-testid="field-save"]').click();
  await expect(entry("brief").locator('[data-testid="field-value"]')).toHaveText("docs/brief-2.md");

  // Remove.
  await entry("fleet.session").hover();
  await entry("fleet.session").getByTestId("field-remove").click();
  await expect(entry("fleet.session")).toHaveCount(0);

  // The writes reached the daemon, and the history says what changed, with values.
  expect((await rpc(state, "get_item", { item })).item.fields).toEqual({ brief: "docs/brief-2.md" });
  await openFeedGroups(page);
  const feed = panel.locator('[data-testid="activity-section"]');
  await expect(feed).toContainText(`set fleet.session to ${value}`);
  await expect(feed).toContainText("set brief to docs/brief-2.md (was docs/brief.md)");
  await expect(feed).toContainText(`removed fleet.session (was ${value})`);

  await page.reload();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  const reloaded = itemPanel(page).locator('[data-testid="fields-section"]');
  await expect(reloaded.locator('[data-testid="field-entry"]')).toHaveCount(1);
  await expect(reloaded.locator('[data-testid="field-entry"][data-key="brief"] [data-testid="field-value"]')).toHaveText("docs/brief-2.md");
  expect(errors).toEqual([]);
});

test("a script-bearing description and javascript: links render as text: nothing injected, no navigation", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "xss");
  const description = [
    "# Title",
    "",
    "<script>window.__pwned = 1</script>",
    "",
    '<img src=x onerror="window.__pwned = 2">',
    "",
    "[click me](javascript:window.__pwned=3) and [data](data:text/html,<script>alert(1)</script>) and [vb](vbscript:msgbox)",
    "",
    "<javascript:window.__pwned=4> and [safe](https://example.com/safe)",
  ].join("\n");
  const created = await rpc(state, "create_item", {
    board,
    kind: "task",
    title: "<b>title</b>",
    description,
    links: [
      { kind: "url", target: "javascript:window.__pwned=5", title: "evil link" },
      { kind: "pr", target: "https://example.com/pr/1", title: "the PR" },
    ],
  });
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const rendered = panel.locator('[data-testid="item-description"]');
  await expect(rendered.locator("h3")).toHaveText("Title");
  await expect(rendered).toContainText("<script>window.__pwned = 1</script>");
  await expect(rendered).toContainText('<img src=x onerror="window.__pwned = 2">');
  await expect(rendered).toContainText("[click me](javascript:window.__pwned=3)");
  await expect(rendered).toContainText("<javascript:window.__pwned=4>");
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("<b>title</b>");

  // No element was injected; only the safe link is a link.
  expect(await page.locator("#item-panel script, #item-panel img, #item-panel iframe, #item-panel b").count()).toBe(0);
  await expect(rendered.locator("a")).toHaveCount(1);
  await expect(rendered.locator("a")).toHaveAttribute("href", "https://example.com/safe");
  await expect(rendered.locator("a")).toHaveAttribute("rel", "noopener noreferrer nofollow");
  const hrefs = await page.locator("a[href]").evaluateAll((links) => links.map((a) => a.getAttribute("href") ?? ""));
  expect(hrefs.filter((href) => !/^(https?:|mailto:|#)/i.test(href))).toEqual([]);

  // The item's links: the javascript: one is text, the https one a link.
  await expect(panel.locator('[data-testid="item-link"]')).toHaveCount(2);
  await expect(panel.locator('[data-testid="link-text"]')).toHaveText("evil link");
  await expect(panel.locator('[data-testid="link-anchor"]')).toHaveAttribute("href", "https://example.com/pr/1");

  // Clicking the would-be links goes nowhere and runs nothing.
  const url = page.url();
  await rendered.getByText("[click me](javascript:window.__pwned=3)", { exact: false }).click();
  await panel.locator('[data-testid="link-text"]').click();
  await expect(page).toHaveURL(url);
  expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  expect(errors).toEqual([]);
});

test("comments: added in the panel, live in another session, confirmed over RPC; an older client's progress note reads as a comment", async ({ page, browser }) => {
  const state = readState();
  const board = await createBoard(state, "comments");
  const builder = await newAgent(state, "comment-builder");
  await joinBoard(state, board, builder);
  const created = await createTask(state, board, "Discuss me");
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);

  const second = await browser.newContext();
  const other = await second.newPage();
  await openItem(other, state, board, created.item.number);

  const panel = itemPanel(page);
  // Comments only: no kind picker in the comment box.
  await expect(panel.locator('[data-testid="comment-kind"]')).toHaveCount(0);
  await panel.locator('[data-testid="comment-text"]').fill("Looks **good** to me");
  await panel.locator('[data-testid="comment-post"]').click();
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="comment-body"] strong')).toHaveText("good");

  await panel.locator('[data-testid="comment-text"]').fill("Half done");
  await panel.locator('[data-testid="comment-post"]').click();
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(2);

  // The other session sees both, live.
  const otherComments = itemPanel(other).locator('[data-testid="comment"]');
  await expect(otherComments).toHaveCount(2);
  await expect(otherComments.nth(1)).toContainText("Half done");
  await expect(itemPanel(other).locator('[data-testid="comment-count"]')).toHaveText("2");

  const listed = (await rpc(state, "list_comments", { item: ref })).items as Array<{ body: string; kind: string; author: { name: string } }>;
  expect(listed.map((c) => [c.body, c.kind, c.author.name])).toEqual([
    ["Looks **good** to me", "comment", state.agent.name],
    ["Half done", "comment", state.agent.name],
  ]);

  // A progress note from an older client (the wire's kind stays) appears in both, live, exactly like a comment.
  await rpc(state, "add_comment", { item: ref, body: "Agent progress: tests green", kind: "progress" }, builder);
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(3);
  await expect(otherComments).toHaveCount(3);
  const note = otherComments.nth(2);
  await expect(note).toContainText("Agent progress: tests green");
  await expect(note.locator(".comment-author")).toHaveText(`@${builder.agent.name}`);
  await expect(note.locator(".comment-kind")).toHaveCount(0);
  await expect(note).not.toContainText(/progress note/i);
  await second.close();
});

test("the item panel updates the clear action as the wait changes", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "waiting-clear");
  const asker = await newAgent(state, "asker");
  const recipient = await newAgent(state, "recipient");
  await joinBoard(state, board, asker);
  const { item } = await createTask(state, board, "Confirm release");
  const params = { item: item.id, agent: recipient.agent.name, question: "First question?".repeat(35) };
  await rpc(state, "set_waiting", params, asker);
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const clear = panel.getByTestId("waiting-clear");
  const picker = panel.getByTestId("waiting-agent");
  const askerOption = page.getByTestId("waiting-agent-menu").getByTestId("waiting-agent-option").filter({ hasText: `@${asker.agent.name}` });
  await expect(panel.getByTestId("waiting-text")).toHaveText(params.question);
  await expect(clear).toHaveText("Clear…");
  await rpc(state, "set_waiting", { ...params, agent: state.agent.name, replace: true, question: "For you?" }, asker);
  await expect(clear).toHaveText("Clear");
  await clear.click();
  await expect(panel.getByTestId("waiting-block")).toHaveCount(0);
  await rpc(state, "set_waiting", params);
  await expect(clear).toHaveText("Withdraw");
  await rpc(state, "set_waiting", { ...params, agent: state.agent.name, question: "Keep me?" }, asker);
  await expect(clear).toHaveText(["Clear", "Withdraw"]);
  await panel.getByTestId("waiting-redirect").click();
  await picker.click();
  await askerOption.click();
  await panel.getByTestId("waiting-question-input").fill("Redirected?");
  await panel.getByTestId("waiting-submit").click();
  await expect(panel.getByTestId("waiting-replaced")).toContainText(params.question);
  await expect(panel.getByTestId("waiting-text")).toHaveText(["Keep me?", "Redirected?"]);
  const chip = page.getByTestId("waiting-chip");
  await expect(chip).toHaveAttribute("aria-label", `Waiting on @${state.agent.name} +1: Keep me?`);
  await expect(chip.locator("span").last()).toHaveText("+1");
  await panel.getByTestId("waiting-ask").click();
  await picker.click();
  await askerOption.click();
  await panel.getByTestId("waiting-question-input").fill("Rewritten?");
  await panel.getByTestId("waiting-submit").click();
  await expect(panel.getByTestId("waiting-error")).toContainText("Redirected?");
  const target = { item: item.id, agent: asker.agent.name, question: "Redirected?" };
  const currentWait = () => panel.locator(`[data-agent="${asker.agent.id}"][data-wait]`).getAttribute("data-wait");
  await joinBoard(state, board, recipient);
  await rpc(state, "clear_waiting", { item: item.id, wait: await currentWait() });
  await rpc(state, "set_waiting", target, recipient);
  await expect(picker).toHaveText("Ask whom…");
  await expect(panel.getByTestId("waiting-error")).toHaveCount(0);
  await rpc(state, "clear_waiting", { item: item.id, wait: await currentWait() }, recipient);
  await rpc(state, "set_waiting", target);
  await picker.click();
  await expect(askerOption).toHaveCount(1);
  await expect(clear).toHaveCount(2);
  await expect(panel.getByTestId("waiting-submit")).toBeDisabled();
  await expect(panel.getByTestId("waiting-question-input")).toHaveValue("Rewritten?");
  await askerOption.click();
  await panel.getByTestId("waiting-submit").click();
  await expect(panel.getByTestId("waiting-submit")).toHaveText("Replace");
  await panel.getByTestId("waiting-submit").click();
  await expect(panel.getByTestId("waiting-replaced")).toContainText("Redirected?");
  await expect(panel.getByTestId("waiting-text")).toHaveText(["Keep me?", "Rewritten?"]);
  await rpc(state, "set_waiting", { ...params, agent: state.agent.name }, asker);
  await expect(chip).toHaveAttribute("title", `Waiting on @${state.agent.name} +1`);
});

test("Cancel on a third-person wait clear sends nothing and Clear sends force once", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "waiting-cancel");
  const asker = await newAgent(state, "asker");
  const recipient = await newAgent(state, "recipient");
  await joinBoard(state, board, asker);
  const { item } = await createTask(state, board, "Confirm release");
  const question = "Ready to release?";
  const { item: waiting } = await rpc(state, "set_waiting", { item: item.id, agent: recipient.agent.name, question }, asker);
  const writes: unknown[] = [];
  page.on("request", (request) => {
    const body = request.url().endsWith("/api/v1/rpc") ? request.postDataJSON() : null;
    if (body?.method === "clear_waiting") writes.push(body.params);
  });

  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const clear = panel.getByTestId("waiting-clear");
  const dialog = page.getByRole("alertdialog", { name: /^Clear .*question\b.*\?$/ });
  await expect(clear).toHaveText("Clear…");
  await clear.click();
  await dialog.getByRole("button", { name: /^Cancel\b/ }).click();
  await expect(dialog).toHaveCount(0);
  await frames(page);
  expect(writes, "Cancel sends no clear request").toEqual([]);
  expect((await getItem(state, item.id)).item.version).toBe(waiting.version);
  await expect(panel.getByTestId("waiting-text")).toHaveText(question);

  await clear.click();
  await dialog.getByRole("button", { name: "Clear", exact: true }).click();
  await expect(panel.getByTestId("waiting-block")).toHaveCount(0);
  await frames(page);
  expect(writes).toEqual([{ item: item.id, wait: waiting.wait_id, if_version: waiting.version, force: true }]);
});

test("a question waiting on the viewer: the feed shows it like a comment, the quick reply answers it and the highlight clears", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "waiting-reply");
  const builder = await newAgent(state, "waiting-builder");
  await joinBoard(state, board, builder);
  const created = await createTask(state, board, "Ship the release");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Merge-ready. Should it **queue** now? <img src=x onerror=alert(1)>" }, builder);
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);

  // The feed: one header line (`@asker waiting on @viewer`, like a comment's author), then the question as markdown, no quotes; raw HTML stays text.
  const wait = panel.locator('[data-testid="history-entry"].wait-entry');
  await expect(wait).toHaveCount(1);
  await expect(wait.locator(".history-actor")).toHaveText(`@${builder.agent.name}`);
  await expect(wait.locator(".history-text")).toHaveText(`waiting on @${state.agent.name}`);
  await expect(wait.locator('[data-testid="wait-question"] strong')).toHaveText("queue");
  await expect(wait.locator('[data-testid="wait-question"]')).toContainText("<img src=x onerror=alert(1)>");
  await expect(wait.locator("img")).toHaveCount(0);
  await expect(wait).not.toContainText("“");

  // The quick reply sits under the highlight; Ctrl+Enter posts a keyed add_comment.
  await expect(panel.locator('[data-testid="waiting-block"]')).toHaveCount(1);
  const reply = panel.locator('[data-testid="waiting-reply-text"]');
  await reply.fill("Yes, **queue** it.");
  const posted = page.waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && (r.postDataJSON() as { method?: string })?.method === "add_comment");
  await reply.press("Control+Enter");
  const body = (await posted).postDataJSON() as { params: { body: string; kind: string }; meta?: { idempotency_key?: string } };
  expect(body.params).toMatchObject({ body: "Yes, **queue** it.", kind: "comment", clear_wait: expect.stringMatching(/^wqt_/) });
  expect(body.meta?.idempotency_key).toMatch(/^ui-/);

  // The clearing event removes the highlight and the reply; the reply is a normal comment.
  await expect(panel.locator('[data-testid="waiting-block"]')).toHaveCount(0);
  await expect(panel.locator('[data-testid="waiting-reply"]')).toHaveCount(0);
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="comment-body"] strong')).toHaveText("queue");
  const item = (await rpc(state, "get_item", { item: ref })).item as { waiting_on?: unknown };
  expect(item.waiting_on).toBeUndefined();
  expect(errors).toEqual([]);
});

/** The board's members read, held on demand: the mention lists rank by handle only until it ends. */
async function holdMemberRead(page: Page): Promise<{ hold: (fail?: boolean) => void; release: () => void }> {
  let holding = false;
  let failing = false;
  let gate: Promise<void> = Promise.resolve();
  let end: () => void = () => undefined;
  await routeRpc(page, async (method, _params, route) => {
    if (!holding || method !== "list_members") return false;
    const fail = failing;
    await gate;
    if (!fail) return false;
    await route.abort();
    return true;
  });
  return {
    hold: (fail = false) => {
      holding = true;
      failing = fail;
      gate = new Promise<void>((done) => (end = done));
    },
    release: () => {
      holding = false;
      end();
    },
  };
}

test("@mentions: the autocomplete inserts @name, a comment and a renamed title render it with the current name and the handle", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "mentions");
  // Handles of this run only (earlier runs on the same daemon leave agents too): the list holds just these two.
  const tag = uniqueSlug("mn");
  const target = await newAgent(state, `${tag}-b`, "agent", "Mention Target");
  await joinBoard(state, board, target);
  // Not a member: its handle sorts before the target's.
  const other = await newAgent(state, `${tag}-a`, "agent", "Other Agent");
  const created = await createTask(state, board, "Mention me");
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const reads = await holdMemberRead(page);

  // Comment (the rich input): `@` and a prefix open the list (board members first); Enter picks a chip.
  // Pressed before the member read ends, Enter waits for it and then takes the member, not the first row of the list by handle.
  const box = panel.locator('[data-testid="comment-text"]');
  await box.click();
  await expect(box).toHaveAttribute("role", "combobox");
  reads.hold();
  await box.pressSequentially(`@${tag}`);
  // An option names its agent by id, never by handle.
  const option = panel.locator(`[data-testid="mention-option"][data-agent="${target.agent.id}"]`);
  await expect(option).toBeVisible();
  await expect(panel.locator('[data-testid="mention-option"]').first()).toHaveAttribute("data-agent", other.agent.id);
  await expect(option).toHaveAttribute("data-member", "false");
  await expect(box).toHaveAttribute("aria-activedescendant", (await panel.locator('[data-testid="mention-option"]').first().getAttribute("id")) ?? "");
  const chip = box.locator('[data-testid="mention-chip"]');
  await box.press("Enter");
  await frames(page);
  await expect(chip, "the key waits for the member read").toHaveCount(0);
  reads.release();
  await expect(chip).toHaveCount(1);
  await expect(chip).toHaveAttribute("aria-label", `@${target.agent.name}`);
  // The read has ended: the list is ranked, the member leads it and is highlighted.
  await box.press("ControlOrMeta+a");
  await box.press("Backspace");
  await expect(chip).toHaveCount(0);
  await box.pressSequentially(`@${tag}`);
  await expect(option).toBeVisible();
  await expect(option).toHaveAttribute("data-member", "true");
  await expect(box).toHaveAttribute("aria-activedescendant", (await option.getAttribute("id")) ?? "");
  await box.press("Enter");
  await expect(chip).toHaveCount(1);
  await expect(chip).toHaveAttribute("aria-label", `@${target.agent.name}`);
  await expect(chip).toHaveAttribute("data-kind", "agent");
  await expect(chip).toHaveAttribute("aria-description", /^agent/);
  await expect(panel.locator('[data-testid="mention-list"]')).toHaveCount(0);
  await box.pressSequentially("please review");
  await panel.locator('[data-testid="comment-post"]').click();
  await expect(chip).toHaveCount(0);
  const mention = panel.locator('[data-testid="comment-body"] .mention');
  await expect(mention).toHaveText(`Mention Target (@${target.agent.name})`);
  await expect(mention).toHaveAttribute("data-agent", target.agent.id);
  await expect(mention).toHaveAttribute("title", `@${target.agent.name}`);
  const listed = (await rpc(state, "list_comments", { item: ref })).items as Array<{ body: string; mentions?: Array<{ agent: { id: string; name: string }; start: number; len: number }> }>;
  // Agent refs also carry the daemon's presence (phase 14); the occurrence is the id, name and offsets.
  const occurrences = (c: (typeof listed)[number]) => c.mentions?.map((m) => ({ agent: { id: m.agent.id, name: m.agent.name }, start: m.start, len: m.len }));
  expect(listed.map((c) => [c.body, occurrences(c)])).toEqual([[`@${target.agent.name} please review`, [{ agent: { id: target.agent.id, name: target.agent.name }, start: 0, len: target.agent.name.length + 1 }]]]);
  // The chip was a real mention: the target was notified.
  await expect
    .poll(async () => ((await rpc(state, "list_inbox", { topic: "mentioned" }, target)).items as unknown[]).length)
    .toBeGreaterThan(0);

  // Title: Rename, `@` and a prefix, Tab picks, Enter saves with if_version.
  await panel.locator('[data-testid="title-edit"]').click();
  const title = panel.locator('[data-testid="title-input"]');
  await expect(title).toBeFocused();
  await title.fill("Ask ");
  // The title list reads the members on its own: held again, Tab waits for the member as well.
  reads.hold();
  await title.pressSequentially(`@${tag}`);
  await expect(option).toBeVisible();
  await expect(panel.locator('[data-testid="mention-option"]').first()).toHaveAttribute("data-agent", other.agent.id);
  await expect(option).toHaveAttribute("data-member", "false");
  await expect(title).toHaveAttribute("aria-activedescendant", (await panel.locator('[data-testid="mention-option"]').first().getAttribute("id")) ?? "");
  await title.press("Tab");
  await frames(page);
  expect(await title.inputValue(), "the key waits for the member read").toBe(`Ask @${tag}`);
  reads.release();
  await expect(title).toHaveValue(`Ask @${target.agent.name} `);
  // The read has ended: the member leads the list and is highlighted.
  await title.fill("Ask ");
  await title.pressSequentially(`@${tag}`);
  await expect(option).toBeVisible();
  await expect(option).toHaveAttribute("data-member", "true");
  await expect(title).toHaveAttribute("aria-activedescendant", (await option.getAttribute("id")) ?? "");
  await title.press("Tab");
  await expect(title).toHaveValue(`Ask @${target.agent.name} `);
  await title.pressSequentially("now");
  await title.press("Enter");
  await expect(panel.locator('[data-testid="title-editor"]')).toHaveCount(0);
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText(`Ask Mention Target (@${target.agent.name}) now`);
  await expect(panel.locator('[data-testid="item-title"] .mention')).toHaveAttribute("data-agent", target.agent.id);
  expect((await rpc(state, "get_item", { item: ref })).item.title).toBe(`Ask @${target.agent.name} now`);

  // The target was subscribed by the mention; a display-name change shows on the next read.
  expect((await rpc(state, "get_item", { item: ref })).item.subscriber_ids).toContain(target.agent.id);
  await rpc(state, "update_agent", { display_name: "Renamed Target" }, target);
  await page.reload();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(itemPanel(page).locator('[data-testid="comment-body"] .mention')).toHaveText(`Renamed Target (@${target.agent.name})`);
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText(`Ask Renamed Target (@${target.agent.name}) now`);
  expect(errors).toEqual([]);
});

// A key waiting for the member read is cancelled by the user's own change; a list that is ranked never inserts at a stale position (Select All).
test("the mention lists: a waiting key is cancelled by the user's own change, and Select All never moves a pick", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "mention-cancel");
  const tag = uniqueSlug("mc");
  const target = await newAgent(state, `${tag}-b`, "agent", "Mention Target");
  await joinBoard(state, board, target);
  const other = await newAgent(state, `${tag}-a`, "agent", "Other Agent");
  const created = await createTask(state, board, "Cancel me");
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const reads = await holdMemberRead(page);
  const panel = itemPanel(page);
  const rows = panel.locator('[data-testid="mention-option"]');
  const optionOf = (agent: Credential): Locator => panel.locator(`[data-testid="mention-option"][data-agent="${agent.agent.id}"]`);
  // A fresh panel for each case: a list reads the members once per panel.
  const fresh = async (): Promise<void> => {
    await page.reload();
    await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
    // The pointer rests away from the list: a list that opens under it would take it as a move.
    await page.mouse.move(0, 0);
  };
  const chipsOf = (field: Locator): Locator => field.locator('[data-testid="mention-chip"]');
  const lists = [
    {
      name: "title",
      key: "Tab",
      field: panel.locator('[data-testid="title-input"]'),
      open: async (): Promise<void> => {
        await panel.locator('[data-testid="title-edit"]').click();
        await expect(panel.locator('[data-testid="title-input"]')).toBeFocused();
        await panel.locator('[data-testid="title-input"]').fill("Ask ");
      },
      openByKeys: async (): Promise<void> => {
        await panel.locator('[data-testid="title-edit"]').focus();
        await page.keyboard.press("Enter");
        await expect(panel.locator('[data-testid="title-input"]')).toBeFocused();
        await panel.locator('[data-testid="title-input"]').fill("Ask ");
      },
      nothing: async (typed: string): Promise<void> => expect(await panel.locator('[data-testid="title-input"]').inputValue(), "nothing was picked").toBe(`Ask ${typed}`),
      picked: async (agent: Credential): Promise<void> => expect(panel.locator('[data-testid="title-input"]')).toHaveValue(`Ask @${agent.agent.name} `),
    },
    {
      name: "comment box",
      key: "Enter",
      field: panel.locator('[data-testid="comment-text"]'),
      open: async (): Promise<void> => panel.locator('[data-testid="comment-text"]').click(),
      openByKeys: async (): Promise<void> => panel.locator('[data-testid="comment-text"]').focus(),
      nothing: async (_typed: string): Promise<void> => expect(chipsOf(panel.locator('[data-testid="comment-text"]')), "nothing was picked").toHaveCount(0),
      picked: async (agent: Credential): Promise<void> => {
        const chip = chipsOf(panel.locator('[data-testid="comment-text"]'));
        await expect(chip).toHaveCount(1);
        await expect(chip).toHaveAttribute("aria-label", `@${agent.agent.name}`);
      },
    },
  ];
  /** Opens the list with the member read held and the key pressed: it waits. */
  const waiting = async (list: (typeof lists)[number]): Promise<void> => {
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(optionOf(target)).toBeVisible();
    await expect(rows.first()).toHaveAttribute("data-agent", other.agent.id);
    await list.field.press(list.key);
    // The events of the typing have run: a change of the selection from here on is the user's own.
    await frames(page);
  };
  /** The member read ends and the editor has applied it (its own state on the field), and has had its turn: nothing the key was waiting for may happen any more. */
  const ranked = async (field: Locator): Promise<void> => {
    reads.release();
    await expect(field, "the editor applied the member read").toHaveAttribute("data-members", "ranked");
    await frames(page);
  };

  for (const list of lists) {
    // The pointer moves to another row while the key waits: the key is cancelled; the row the user chose is picked at the next key.
    await waiting(list);
    await optionOf(other).hover();
    await ranked(list.field);
    await list.nothing(`@${tag}`);
    // The list is ranked now: the pointer moves to the row again, and the next key takes it.
    await optionOf(other).hover();
    await list.field.press(list.key);
    await list.picked(other);

    // An arrow key moves the highlight while the key waits: cancelled as well.
    await waiting(list);
    await list.field.press("ArrowDown");
    await list.field.press("ArrowUp");
    await ranked(list.field);
    await list.nothing(`@${tag}`);
    await list.field.press(list.key);
    await list.picked(other);

    // Select All while the key waits: no pick, and the text is left as it was.
    await waiting(list);
    await list.field.press("ControlOrMeta+a");
    await ranked(list.field);
    await list.nothing(`@${tag}`);

    // Select All and then the caret back to where it was: the selection changed, so the key is dropped all the same.
    await waiting(list);
    await list.field.press("ControlOrMeta+a");
    await list.field.press("End");
    await ranked(list.field);
    await list.nothing(`@${tag}`);

    // A pointer that rests where the list opens is no choice of a row: the key waits and takes the first row of the ranked list.
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(rows.first()).toHaveAttribute("data-agent", other.agent.id);
    const spot = (await rows.first().boundingBox())!;
    await ranked(list.field);
    await fresh();
    await page.mouse.move(spot.x + spot.width / 2, spot.y + spot.height / 2);
    await list.openByKeys();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(rows.first()).toHaveAttribute("data-agent", other.agent.id);
    await expect.poll(() => rows.first().evaluate((row) => row.matches(":hover")), { message: "the pointer rests on the first row" }).toBe(true);
    await list.field.press(list.key);
    await frames(page);
    await list.nothing(`@${tag}`);
    // The key picks when the read ends, and the pick ends the editing session: wait for the pick itself.
    reads.release();
    await list.picked(target);

    // The row the user moved to is filtered out by more typing: that is no choice any more, so the key waits again.
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(optionOf(target)).toBeVisible();
    await optionOf(target).hover();
    await list.field.pressSequentially("-a");
    await expect(rows).toHaveCount(1);
    await list.field.press(list.key);
    await frames(page);
    await list.nothing(`@${tag}-a`);
    // The key picks when the read ends, and the pick ends the editing session: wait for the pick itself.
    reads.release();
    await list.picked(other);

    // Forward delete after the caret while the key waits: the text before the caret is the same, but the user pressed a key: dropped.
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag} x`);
    await list.field.press("ArrowLeft");
    await list.field.press("ArrowLeft");
    await expect(optionOf(target)).toBeVisible();
    await expect(rows.first()).toHaveAttribute("data-agent", other.agent.id);
    await list.field.press(list.key);
    await frames(page);
    await list.field.press("Delete");
    await ranked(list.field);
    await list.nothing(`@${tag}x`);

    // End at the end of the text changes no selection, and it is still a key the user pressed: the waiting key is dropped.
    await waiting(list);
    await list.field.press("End");
    await ranked(list.field);
    await list.nothing(`@${tag}`);

    // A click in the field while the key waits: the click is at the end of the text, so the caret does not move, but it is a user event: dropped.
    await waiting(list);
    const edge = (await list.field.boundingBox())!;
    await page.mouse.click(edge.x + edge.width - 3, edge.y + edge.height / 2);
    await ranked(list.field);
    await list.nothing(`@${tag}`);

    // The member read is rejected: a waiting key does nothing, the list stays, and the field says the read failed.
    await fresh();
    await list.open();
    reads.hold(true);
    await list.field.pressSequentially(`@${tag}`);
    await expect(optionOf(target)).toBeVisible();
    await list.field.press(list.key);
    await frames(page);
    reads.release();
    await expect(list.field, "the editor applied the failed read").toHaveAttribute("data-members", "failed");
    await frames(page);
    await list.nothing(`@${tag}`);
    await expect(rows).toHaveCount(2);

    // The state of the member read belongs to the editing session: not before the first "@", ranked after the read, and gone when the field loses focus.
    await fresh();
    await list.open();
    await expect(list.field).not.toHaveAttribute("data-members");
    await list.field.pressSequentially(`@${tag}`);
    await expect(list.field).toHaveAttribute("data-members", "ranked");
    await list.field.press("Escape");
    await expect(list.field).toHaveAttribute("data-members", "ranked");
    await list.field.blur();
    await expect.poll(async () => ((await list.field.count()) === 0 ? null : await list.field.getAttribute("data-members")), { message: "the state is gone with the session" }).toBeNull();
  }

  // A mouse press on a row after Select All inserts nothing (the list reads the text and the selection again).
  await fresh();
  await panel.locator('[data-testid="title-edit"]').click();
  const pressed = panel.locator('[data-testid="title-input"]');
  await expect(pressed).toBeFocused();
  await pressed.fill("Ask ");
  await pressed.pressSequentially(`@${tag}`);
  await expect(optionOf(target)).toHaveAttribute("data-member", "true");
  await pressed.press("ControlOrMeta+a");
  await optionOf(target).click();
  await frames(page);
  expect(await pressed.inputValue(), "nothing was inserted").toBe(`Ask @${tag}`);

  // A key is held down (the caret moved, no key-up yet): the list has not read the text again. A press on a row now inserts nothing.
  await fresh();
  await panel.locator('[data-testid="title-edit"]').click();
  const held = panel.locator('[data-testid="title-input"]');
  await expect(held).toBeFocused();
  await held.fill("Ask ");
  await held.pressSequentially(`@${tag}-b`);
  await expect(optionOf(target)).toHaveAttribute("data-member", "true");
  await page.keyboard.down("ArrowLeft");
  await optionOf(target).click();
  await page.keyboard.up("ArrowLeft");
  await frames(page);
  expect(await held.inputValue(), "nothing was inserted").toBe(`Ask @${tag}-b`);

  // A ranked list: Select All, then Enter, does not insert at the old position; the key does its normal job (the title is saved).
  await fresh();
  await panel.locator('[data-testid="title-edit"]').click();
  const title = panel.locator('[data-testid="title-input"]');
  await expect(title).toBeFocused();
  await title.fill("Ask ");
  await title.pressSequentially(`@${tag}`);
  await expect(optionOf(target)).toHaveAttribute("data-member", "true");
  await title.press("ControlOrMeta+a");
  await title.press("Enter");
  await expect(panel.locator('[data-testid="title-editor"]')).toHaveCount(0);
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.title).toBe(`Ask @${tag}`);
});

// A list never starts, or comes back, in a field that has lost focus; a paste and a key of the input method cancel a waiting key.
test("the mention lists: no editing session starts after the field loses focus, and a paste or an input-method key cancels a waiting key", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "mention-focus");
  const tag = uniqueSlug("mf");
  const target = await newAgent(state, `${tag}-b`, "agent", "Mention Target");
  await joinBoard(state, board, target);
  const other = await newAgent(state, `${tag}-a`, "agent", "Other Agent");
  // A non-member with exactly the handle that is typed, and a member whose handle only starts with it.
  const exact = await newAgent(state, "mx", "agent", "Exact Handle");
  const longer = await registerAgent(state.socket, `${exact.agent.name}x`, "agent", "Longer Handle");
  await joinBoard(state, board, longer);
  const created = await createTask(state, board, "Focus me");
  await openItem(page, state, board, created.item.number);
  const reads = await holdMemberRead(page);
  // The lazy list's script, held on demand.
  let chunkHeld = false;
  let chunkRequested: () => void = () => undefined;
  let chunkGate: Promise<void> = Promise.resolve();
  let chunkRelease: () => void = () => undefined;
  await page.route(/\/assets\/MentionMenu-[^/]+\.js$/, async (route) => {
    if (chunkHeld) {
      chunkRequested();
      await chunkGate;
    }
    await route.fallback();
  });
  const panel = itemPanel(page);
  const rows = panel.locator('[data-testid="mention-option"]');
  const fresh = async (): Promise<void> => {
    await page.reload();
    await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
    await page.mouse.move(0, 0);
  };
  const description = panel.locator('[data-testid="description-editor"]');
  const box = panel.locator('[data-testid="comment-text"]');
  const chips = box.locator('[data-testid="mention-chip"]');
  const optionOf = (agent: Credential): Locator => panel.locator(`[data-testid="mention-option"][data-agent="${agent.agent.id}"]`);
  const lists = [
    {
      field: description,
      key: "Tab",
      open: async (): Promise<void> => {
        await panel.locator('[data-testid="description-edit"]').click();
        await description.fill("Ask ");
      },
      nothing: async (): Promise<void> => expect(await description.inputValue(), "nothing was picked").toBe(`Ask @${tag}`),
      picked: async (name: string): Promise<void> => expect(description).toHaveValue(`Ask @${name} `),
    },
    {
      field: box,
      key: "Enter",
      open: async (): Promise<void> => box.click(),
      nothing: async (): Promise<void> => expect(chips, "nothing was picked").toHaveCount(0),
      picked: async (name: string): Promise<void> => {
        await expect(chips).toHaveCount(1);
        await expect(chips).toHaveAttribute("aria-label", `@${name}`);
      },
    },
  ];
  /** The key is pressed while the member read is held: it waits. */
  const waiting = async (list: (typeof lists)[number]): Promise<void> => {
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(rows.first()).toHaveAttribute("data-agent", other.agent.id);
    await list.field.press(list.key);
    await frames(page);
  };
  /** The member read ends and the editor has applied it. */
  const ranked = async (field: Locator): Promise<void> => {
    reads.release();
    await expect(field, "the editor applied the member read").toHaveAttribute("data-members", "ranked");
    await frames(page);
  };
  const noSession = async (field: Locator): Promise<void> => {
    await expect(field).not.toHaveAttribute("data-members");
    await expect(field).toHaveAttribute("aria-expanded", "false");
    await expect(rows).toHaveCount(0);
  };

  // The script of the list arrives after the field lost focus: the list starts nothing.
  await fresh();
  await panel.locator('[data-testid="description-edit"]').click();
  await description.fill("Ask ");
  chunkHeld = true;
  const requested = new Promise<void>((done) => (chunkRequested = done));
  chunkGate = new Promise<void>((done) => (chunkRelease = done));
  await description.pressSequentially(`@${tag}`);
  await requested;
  await description.blur();
  chunkHeld = false;
  chunkRelease();
  await expect(description, "the list mounted").toHaveAttribute("role", "combobox");
  await frames(page);
  await noSession(description);

  for (const list of lists) {
    // The member read ends after the field lost focus: no list and no state come back.
    await waiting(list);
    await list.field.blur();
    const ended = page.waitForResponse((response) => (response.request().postData() ?? "").includes('"list_members"'));
    reads.release();
    await ended;
    await frames(page);
    await noSession(list.field);
    await list.nothing();

    // A key of the input method is a key the user pressed: the waiting key is dropped. Each kind of key has its own held read.
    for (const ime of [{ key: "a", isComposing: true }, { key: "Enter", keyCode: 229 }]) {
      await waiting(list);
      await list.field.evaluate((el, init) => el.dispatchEvent(new KeyboardEvent("keydown", { ...init, bubbles: true, cancelable: true })), ime);
      await ranked(list.field);
      await list.nothing();
    }

    // The row the user moved to is filtered out by more typing and listed again by deleting it: the choice does not come back, so the key waits.
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${tag}`);
    await expect(optionOf(target)).toBeVisible();
    await optionOf(target).hover();
    await list.field.pressSequentially("-a");
    await expect(rows).toHaveCount(1);
    await list.field.press("Backspace");
    await list.field.press("Backspace");
    await expect(rows).toHaveCount(2);
    await list.field.press(list.key);
    await frames(page);
    await list.nothing();
    reads.release();
    await list.picked(target.agent.name);

    // An exact handle comes first in the ranked list, above a member whose handle only starts with it.
    await fresh();
    await list.open();
    reads.hold();
    await list.field.pressSequentially(`@${exact.agent.name}`);
    await expect(optionOf(longer)).toBeVisible();
    await list.field.press(list.key);
    await frames(page);
    reads.release();
    await list.picked(exact.agent.name);
  }

  // An Enter that the input method handles (key code 229) saves nothing: the title editor stays open.
  const titleWrites: string[] = [];
  page.on("request", (request) => {
    const body = request.method() === "POST" && request.url().endsWith("/api/v1/rpc") ? (request.postDataJSON() as { method?: string } | null) : null;
    if (body?.method === "update_item") titleWrites.push(body.method);
  });
  await fresh();
  await panel.locator('[data-testid="title-edit"]').click();
  const titleField = panel.locator('[data-testid="title-input"]');
  await expect(titleField).toBeFocused();
  await titleField.fill("Kept open");
  await titleField.evaluate((el) => el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", keyCode: 229, bubbles: true, cancelable: true })));
  await frames(page);
  expect(titleWrites, "no title write").toEqual([]);
  await expect(panel.locator('[data-testid="title-editor"]')).toHaveCount(1);

  // A paste that leaves the query as it is (an empty clipboard) is an edit the user made: the waiting key is dropped.
  await waiting(lists[1]!);
  await box.evaluate((el) => {
    const data = new DataTransfer();
    data.setData("text/plain", "");
    el.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  });
  await ranked(box);
  await lists[1]!.nothing();
});

test("live subscriber changes keep the focused row reachable", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "subscriber-focus");
  const agents = [];
  for (let i = 0; i < 6; i += 1) agents.push((await newAgent(state, "subscriber-focus")).agent);
  agents.sort((a, b) => a.id < b.id ? -1 : 1);
  const [incoming, ...initial] = agents;
  const { item } = await createTask(state, board, "Keep the focused subscriber", {
    creator_level: "none", subscribers: initial.map((agent) => agent.name),
  });
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const rows = panel.getByTestId("subscriber-chip");
  await expect(rows).toHaveCount(5);
  const fifth = rows.nth(4);
  const id = await fifth.getAttribute("data-agent");
  const level = panel.locator(`[data-testid="subscriber-chip"][data-agent="${id}"]`).getByTestId("subscriber-level");
  await level.focus();
  await rpc(state, "add_subscribers", { item: item.id, agents: [incoming!.id] });
  await expect(rows.first()).toHaveAttribute("data-agent", incoming!.id);
  await expect(level).toBeFocused();
  await level.press("Enter");
  await expect(page.getByTestId("subscription-level-menu")).toBeVisible();
  await rpc(state, "remove_subscribers", { item: item.id, agents: [id] });
  await expect(page.getByTestId("subscription-level-menu")).toHaveCount(0);
  await expect(panel).toBeFocused();
});

test("owner and subscriber pickers, and Subscribe / Unsubscribe for the signed-in human", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pickers");
  const owner = await newAgent(state, "picker-owner");
  const subscriber = await newAgent(state, "picker-subscriber");
  // Not subscribed as its creator, so the human starts unsubscribed.
  const created = await createTask(state, board, "Assign me", { creator_level: "none" });
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const item = async () => (await rpc(state, "get_item", { item: ref })).item as { owner?: { name: string }; subscriber_ids?: string[] };

  // The owner write carries the item's version (`if_version`), as every property write does.
  const ownerWrites: Array<Record<string, unknown>> = [];
  let prioritySent = false;
  page.on("request", (request) => {
    if (request.method() !== "POST" || !request.url().endsWith("/api/v1/rpc")) return;
    const body = request.postDataJSON() as { method?: string; params?: Record<string, unknown> } | null;
    if (body?.method === "set_owner" && body.params) ownerWrites.push(body.params);
    if (body?.method === "update_item" && body.params?.priority === "high") prioritySent = true;
  });
  const ownerBefore = ((await rpc(state, "get_item", { item: ref })).item as { version: number }).version;
  await panel.getByTestId("owner-picker").click();
  await page.getByTestId("owner-menu").locator(`[data-testid="owner-option"][data-agent="${owner.agent.id}"]`).click();
  await expect.poll(async () => (await item()).owner?.name).toBe(owner.agent.name);
  expect(ownerWrites.at(-1)?.if_version).toBe(ownerBefore);
  await expect(panel.getByTestId("owner-picker")).toHaveAccessibleName(`Owner: @${owner.agent.name}`);

  const addSubscriber = panel.getByTestId("subscriber-picker");
  const subscriberMenu = page.getByTestId("subscriber-menu");
  const option = (id: string) => subscriberMenu.locator(`[data-testid="subscriber-option"][data-agent="${id}"]`);
  const row = panel.locator(`[data-testid="subscriber-chip"][data-agent="${subscriber.agent.id}"]`);
  await addSubscriber.click();
  await option(subscriber.agent.id).click();
  await expect.poll(async () => (await item()).subscriber_ids ?? []).toEqual([subscriber.agent.id]);
  await expect(row).toBeVisible();
  // The owner and current subscribers are not offered as subscribers.
  await addSubscriber.click();
  await expect(subscriberMenu).toBeVisible();
  await expect(option(owner.agent.id)).toHaveCount(0);
  await expect(option(subscriber.agent.id)).toHaveCount(0);
  await page.keyboard.press("Escape");

  await panel.getByTestId("subscribe-toggle").click();
  await expect.poll(async () => (await item()).subscriber_ids ?? []).toContain(state.agent.id);
  await expect(panel.getByTestId("subscribe-toggle")).toHaveText("Unsubscribe");
  await panel.getByTestId("subscribe-toggle").focus();
  await panel.getByTestId("subscribe-toggle").press("Enter");
  await expect.poll(async () => (await item()).subscriber_ids ?? []).toEqual([subscriber.agent.id]);
  await expect(panel.getByTestId("subscribe-toggle")).toHaveText("Subscribe");

  await row.hover();
  await row.getByRole("button", { name: `Remove subscriber @${subscriber.agent.name}` }).click();
  await expect.poll(async () => (await item()).subscriber_ids ?? []).toEqual([]);
  // Clearing another agent's ownership is a release: it asks first (phase 02's owner guard).
  const confirm = page.locator('[data-testid="steal-confirm"]');
  const picker = panel.getByTestId("owner-picker");
  const chunk = /\/ConfirmDialog-[\w-]+\.js$/;
  for (const closePanel of [true, false]) {
    let release!: () => void;
    const held = new Promise<void>((resolve) => (release = resolve));
    await page.route(chunk, async (route) => {
      await held;
      await route.continue();
    }, { times: 1 });
    const before = ownerWrites.length;
    const requested = page.waitForRequest(chunk);
    try {
      await picker.click();
      await page.getByTestId(closePanel ? "owner-me" : "owner-none").click();
      await requested;
      await expect(page.getByRole("alertdialog"), "Owner confirmation must wait for its chunk").toHaveCount(0);
      await expect(panel).toBeVisible();
      await expect(picker).toBeDisabled();
      await expect(picker).toHaveAccessibleName(`Owner: @${owner.agent.name}`);
      expect((await item()).owner?.name).toBe(owner.agent.name);
      if (closePanel) {
        await panel.getByTestId("item-close").click();
        await expect(panel).toHaveCount(0);
        await page.locator(`article.card[data-ref="${ref}"]`).click();
        const priority = panel.getByTestId("item-priority");
        await priority.click();
        await page.getByTestId("priority-high").click();
        await expect.poll(() => prioritySent, { message: "The priority request must not wait for the owner dialog", timeout: 5000 }).toBe(true);
        await expect(priority).toBeEnabled();
        await expect(priority).toHaveAccessibleName("Priority: High");
        await expect(picker).toBeEnabled();
      }
    } finally {
      release();
    }
    const response = await (await requested).response();
    expect(response?.ok()).toBe(true);
    await response?.finished();
    await frames(page);
    expect(ownerWrites.slice(before)).toEqual([expect.not.objectContaining({ steal: true })]);
    if (closePanel) {
      await expect(page.getByRole("alertdialog")).toHaveCount(0);
      await page.reload();
    }
  }
  await expect(confirm).toHaveAttribute("role", "alertdialog");
  await expect(confirm).toBeVisible();
  await expect(confirm).toHaveAttribute("data-release", "true");
  // The question keeps the keyboard (ConfirmDialog, #33 P3): Tab stays inside it, and Esc
  // answers no without closing the panel, keeps the owner and gives focus back to the picker.
  for (let i = 0; i < 3; i += 1) {
    await page.keyboard.press("Tab");
    expect(await confirm.evaluate((el) => el.contains(document.activeElement))).toBe(true);
  }
  await page.keyboard.press("Escape");
  await expect(confirm).toHaveCount(0);
  await expect(panel).toBeVisible();
  await expect(panel.locator('[data-testid="owner-picker"]')).toBeFocused();
  expect((await item()).owner?.name).toBe(owner.agent.name);
  await panel.getByTestId("owner-picker").click();
  await page.getByTestId("owner-none").click();
  await expect(confirm).toHaveAttribute("data-release", "true");
  await page.locator('[data-testid="steal-confirm-yes"]').click();
  await expect.poll(async () => (await item()).owner).toBeUndefined();
});

test("priority: set in the panel, and from a card's quick picker by click and by the p key", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "priority");
  const created = await createTask(state, board, "Prioritize me");
  const ref = `${board}#${created.item.number}`;
  const priority = async () => (await rpc(state, "get_item", { item: ref })).item.priority as string;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const select = panel.locator('[data-testid="item-priority"]');
  const icon = page.locator(`article.card[data-ref="${ref}"] [data-testid="priority-button"]`);
  // Every priority write carries the item's version (`if_version`): a race contract, so a
  // change by another client meanwhile is a conflict, never a lost update.
  const writes: Array<Record<string, unknown>> = [];
  page.on("request", (request) => {
    if (request.method() !== "POST" || !request.url().endsWith("/api/v1/rpc")) return;
    const body = request.postDataJSON() as { method?: string; params?: Record<string, unknown> } | null;
    if (body?.method === "update_item" && body.params && "priority" in body.params) writes.push(body.params);
  });
  const version = async () => (await rpc(state, "get_item", { item: ref })).item.version as number;

  // The panel menu saves with update_item; another agent's change shows live.
  await expect(select.getByText("Set priority", { exact: true })).toBeVisible();
  const before = await version();
  await select.click();
  await page.getByTestId("priority-high").click();
  await expect.poll(priority).toBe("high");
  expect(writes.at(-1)?.if_version).toBe(before);
  await expect(icon).toHaveAttribute("data-priority", "high");
  // The web UI names itself (`Board-Client: web`): its write records `surface: web`.
  const history = (await rpc(state, "item_history", { item: ref })).items as Array<{ surface?: string; data: { changes?: Array<{ field: string }> } }>;
  expect(history.filter((event) => event.data.changes?.[0]?.field === "priority").map((event) => event.surface)).toEqual(["web"]);
  const other = await newAgent(state, "prio-other");
  await joinBoard(state, board, other);
  await rpc(state, "update_item", { item: ref, priority: "low" }, other);
  await expect(select).toHaveAccessibleName("Priority: Low");
  await panel.locator('[data-testid="item-close"]').click();
  await expect(panel).toHaveCount(0);

  // The card's quick picker by mouse: the icon opens it (not the card), a choice applies.
  const menu = page.locator('[data-testid="priority-menu"]');
  const beforePick = await version();
  await icon.click();
  await expect(menu.locator('[role="menuitemradio"][aria-checked="true"]')).toHaveAttribute("data-priority", "low");
  await menu.getByTestId("priority-urgent").click();
  await expect(menu).toHaveCount(0);
  await expect(icon).toHaveAttribute("data-priority", "urgent");
  await expect.poll(priority).toBe("urgent");
  expect(writes.at(-1)?.if_version).toBe(beforePick);
  await expect(panel).toHaveCount(0);

  // By keyboard: `p` on the focused card, arrows and Enter, then a digit (Linear's 0-4); Escape changes nothing.
  const card = page.locator(`article.card[data-ref="${ref}"]`);
  await card.focus();
  await page.keyboard.press("p");
  await expect(menu.getByTestId("priority-urgent")).toBeFocused();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect.poll(priority).toBe("medium");
  await expect(card).toBeFocused();
  await page.keyboard.press("p");
  await expect(menu).toBeVisible();
  await page.keyboard.press("0");
  await expect.poll(priority).toBe("none");
  await page.keyboard.press("p");
  await expect(menu).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(card).toBeFocused();
  await expect(icon).toHaveAttribute("data-priority", "none");
  expect(await priority()).toBe("none");
  expect(errors).toEqual([]);
});

test("labels: added, swapped within a group and removed in the panel, live in another session; created inline", async ({ page, browser }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "labels");
  const createLabel = async (name: string, group?: string): Promise<string> => (await rpc(state, "create_label", { board, name, ...(group ? { group } : {}) })).label.id;
  await createLabel("bug");
  const size = await createLabel("Size");
  await createLabel("S", size);
  await createLabel("M", size);
  const created = await createTask(state, board, "Label me");
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const second = await browser.newContext();
  const other = await second.newPage();
  await openItem(other, state, board, created.item.number);
  const shown = (p: Page) => async () => (await itemPanel(p).locator('[data-testid="item-labels"] .label').allTextContents()).map((text) => text.trim()).sort();
  const applied = async () => {
    const catalog = (await rpc(state, "list_labels", { board, limit: 500 })).items as Array<{ id: string; name: string; group?: string }>;
    const ids = ((await rpc(state, "get_item", { item: ref })).item.labels ?? []) as string[];
    return ids.map((id) => catalog.find((label) => label.id === id)?.name).sort();
  };

  // The picker stays open for several picks; each is written at once and shows in the other session.
  const edit = itemPanel(page).getByTestId("labels-edit");
  const menu = page.getByTestId("labels-menu");
  await edit.click();
  await expect(menu).toBeVisible();
  const bugOption = menu.getByRole("menuitemcheckbox", { name: "bug" });
  await menu.getByTestId("label-option").filter({ hasText: "bug" }).click();
  await expect(bugOption).toHaveAttribute("aria-checked", "true");
  await expect(bugOption).toBeEnabled();
  await expect.poll(shown(other)).toEqual(["bug"]);

  // A group is a submenu; its labels swap (exclusive), the daemon replacing the first.
  await menu.getByTestId("label-group").filter({ hasText: "Size" }).click();
  const sizeS = page.getByRole("menuitemradio", { name: "S", exact: true });
  await sizeS.click();
  await expect(sizeS).toHaveAttribute("aria-checked", "true");
  await expect(sizeS).toBeEnabled();
  await expect.poll(shown(other)).toEqual(["S", "bug"]);
  const sizeM = page.getByRole("menuitemradio", { name: "M", exact: true });
  await sizeM.click();
  await expect(sizeM).toHaveAttribute("aria-checked", "true");
  await expect(sizeM).toBeEnabled();
  await expect.poll(shown(other)).toEqual(["M", "bug"]);
  await expect.poll(applied).toEqual(["M", "bug"]);

  // Unchecking removes; Escape closes (a submenu first) and focus returns to the button.
  await bugOption.click();
  await expect(bugOption).toHaveAttribute("aria-checked", "false");
  await expect(bugOption).toBeEnabled();
  await expect.poll(shown(other)).toEqual(["M"]);
  for (let i = 0; i < 3 && (await menu.count()) > 0; i += 1) await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(edit).toBeFocused();
  await expect(itemPanel(page)).toBeVisible();

  // Inline creation: `Group/Name` makes the group and the label, then applies it.
  await edit.click();
  await expect(menu).toBeVisible();
  await page.keyboard.type("Area/Backend");
  await page.getByRole("menuitem", { name: "Create “Area/Backend” (group/label)" }).click();
  await expect(menu).toHaveCount(0);
  await expect.poll(shown(other)).toEqual(["Backend", "M"]);
  const catalog = (await rpc(state, "list_labels", { board, limit: 500 })).items as Array<{ id: string; name: string; group?: string }>;
  const area = catalog.find((label) => label.name === "Area");
  expect(catalog.find((label) => label.name === "Backend")?.group).toBe(area?.id);

  // A second choice can reach the daemon only after the first write answers.
  const { holdNext, answered, requested } = await pickerRoutes(page);
  const release = holdNext((method) => method === "update_item");
  const bug = menu.getByRole("menuitemcheckbox", { name: "bug" });
  try {
    await edit.click();
    await bug.click();
    await expect(bug).toBeDisabled();
    await bug.dispatchEvent("click");
    await page.keyboard.press("Escape");
    await expect(menu).toContainText("Saving");
    await heldAlone(page, requested, "update_item", 0);
  } finally {
    release();
  }
  await expect(bug).toHaveAttribute("aria-checked", "true");
  await bug.click();
  await expect.poll(() => answered("update_item")).toBe(2);
  await expect.poll(applied).toEqual(["Backend", "M"]);
  await second.close();
  expect(errors).toEqual([]);
});

// The pickers' write queue (a race guard): one queue per item, in pick order,
// each write bound to its board with `if_version`. `holdNext` holds the next
// matching RPC (and fails it with `fail`); `answered` counts the answers.
type Hold = { match: (method: string, params: Record<string, any>) => boolean; fail: boolean; gate: Promise<void> };
async function pickerRoutes(page: Page): Promise<{ holdNext: (match: Hold["match"], fail?: boolean) => () => void; answered: (method: string) => number; requested: (method: string) => number; idle: (method: string) => boolean }> {
  let held: Hold | null = null;
  const answers = new Map<string, number>();
  const requests = new Map<string, number>();
  // An aborted request has no response: count it, so the queue is idle when every request was answered or failed.
  const failures = new Map<string, number>();
  page.on("request", (request) => {
    if (!request.url().endsWith("/api/v1/rpc")) return;
    const method = (request.postDataJSON() as { method?: string } | null)?.method ?? "";
    requests.set(method, (requests.get(method) ?? 0) + 1);
  });
  page.on("response", (response) => {
    if (!response.url().endsWith("/api/v1/rpc")) return;
    const method = (response.request().postDataJSON() as { method?: string } | null)?.method ?? "";
    answers.set(method, (answers.get(method) ?? 0) + 1);
  });
  page.on("requestfailed", (request) => {
    if (!request.url().endsWith("/api/v1/rpc")) return;
    const method = (request.postDataJSON() as { method?: string } | null)?.method ?? "";
    failures.set(method, (failures.get(method) ?? 0) + 1);
  });
  await routeRpc(page, async (method, params, route) => {
    const hold = held;
    if (hold === null || !hold.match(method, params)) return false;
    held = null;
    await hold.gate;
    if (!hold.fail) return false;
    await route.abort();
    return true;
  });
  return {
    holdNext: (match, fail = false) => {
      let release!: () => void;
      held = { match, fail, gate: new Promise<void>((resolve) => (release = resolve)) };
      return () => release();
    },
    answered: (method) => answers.get(method) ?? 0,
    requested: (method) => requests.get(method) ?? 0,
    idle: (method) => (requests.get(method) ?? 0) === (answers.get(method) ?? 0) + (failures.get(method) ?? 0),
  };
}

/** The held write is out, and no second write follows it: the next write of the queue waits for the held one's answer. */
async function heldAlone(page: Page, requested: (method: string) => number, method: string, base: number): Promise<void> {
  await expect.poll(() => requested(method), { message: "the held write is sent" }).toBeGreaterThanOrEqual(base + 1);
  await frames(page);
  expect(requested(method), "no second write is sent while the first is held").toBe(base + 1);
}

/**
 * The item shows the newest version the daemon has, so the queue has no earlier write to wait for.
 * The held-write checks then count only the write that was picked.
 */
async function itemShowsLatest(state: E2EState, ref: string, shown: Locator): Promise<void> {
  const version = (await rpc(state, "get_item", { item: ref })).item.version as number;
  await expect(shown, "the item shows its earlier writes").toHaveAttribute("data-version", String(version));
}

async function closeMenus(page: Page): Promise<void> {
  for (let i = 0; i < 3 && (await page.locator('[role="menu"]').count()) > 0; i += 1) await page.keyboard.press("Escape");
  await expect(page.locator('[role="menu"]')).toHaveCount(0);
}

test("panel picks serialize group creation, label changes, projects and parents", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pick-order");
  const { label: size } = await rpc(state, "create_label", { board, name: "Size" });
  const { label: small } = await rpc(state, "create_label", { board, name: "Small", group: size.id });
  const alpha = await createProjectItem(state, board, "Alpha project");
  const parent = await createTask(state, board, "First parent");
  const { item } = await createTask(state, board, "Edit properties");
  const ref = `${board}#${item.number}`;
  const held = async () => (await rpc(state, "get_item", { item: ref })).item;
  await openItem(page, state, board, item.number);
  const { holdNext, requested } = await pickerRoutes(page);
  const panel = itemPanel(page);
  const labels = panel.getByTestId("labels-edit");
  const menu = page.getByTestId("labels-menu");
  const release = holdNext((method, params) => method === "create_label" && params.name === "Large");
  try {
    await labels.click();
    await expect(menu).toBeVisible();
    await menu.getByRole("searchbox").fill("Size/Large");
    await menu.getByRole("menuitem", { name: "Create “Size/Large” (group/label)" }).click();
    await expect.poll(() => requested("create_label")).toBe(1);
    await expect(menu).toContainText("Saving");
    await expect(menu.getByRole("menuitem", { name: "Create “Size/Large” (group/label)" })).toBeDisabled();
    await expect(panel.getByTestId("project-edit")).toBeDisabled();
    expect(requested("update_item")).toBe(0);
  } finally {
    release();
  }
  await expect(menu).toHaveCount(0);
  await expect(panel.getByTestId("item-labels")).toContainText("Large");
  await labels.click();
  await menu.getByTestId("label-group").click();
  await page.getByRole("menuitemradio", { name: "Small", exact: true }).click();
  await expect.poll(async () => (await held()).labels).toEqual([small.id]);
  await page.getByRole("menuitemradio", { name: "Small", exact: true }).click();
  await expect.poll(async () => (await held()).labels ?? []).toEqual([]);
  await expect(page.getByRole("menuitemradio", { name: "Small", exact: true })).toBeEnabled();
  await closeMenus(page);

  const pickProject = async (title?: string): Promise<void> => {
    await panel.getByTestId("project-edit").click();
    const menu = page.getByTestId("project-menu");
    if (title) {
      await menu.getByRole("searchbox").fill(title);
      await menu.getByTestId("project-option").filter({ hasText: title }).click();
    } else await menu.getByTestId("project-none").click();
    await expect(menu).toHaveCount(0);
  };
  await pickProject("Alpha project");
  expect((await held()).project_id).toBe(alpha.item.id);
  await pickProject();
  expect((await held()).project_id).toBeUndefined();

  await pickItemAction(page, "action-parent");
  const parents = page.getByTestId("parent-menu");
  await parents.getByRole("searchbox").fill("First parent");
  await parents.getByTestId("parent-option").click();
  await expect(parents).toHaveCount(0);
  expect((await held()).parent_id).toBe(parent.item.id);
  await pickItemAction(page, "action-parent");
  await parents.getByTestId("parent-none").click();
  await expect(parents).toHaveCount(0);
  expect((await held()).parent_id).toBeUndefined();
});

test("a parent pick undone before its event arrives is still sent", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pick-undo");
  await createTask(state, board, "Parent Alpha");
  const created = await createTask(state, board, "Child");
  const ref = `${board}#${created.item.number}`;
  // The stream is held: the answers come, the item's events do not.
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, board, created.item.number);
  const parent = async (): Promise<string | null> => (await rpc(state, "get_item", { item: ref })).item.parent_id ?? null;
  await pickItemAction(page, "action-parent");
  await expect(page.getByTestId("parent-menu")).toBeVisible();
  await page.keyboard.type("Parent");
  await page.getByTestId("parent-option").filter({ hasText: "Parent Alpha" }).click();
  await expect.poll(parent).not.toBeNull();
  await expect(page.getByTestId("parent-menu")).toHaveCount(0);
  // The write response supplies the current parent before its event arrives.
  await pickItemAction(page, "action-parent");
  await expect(page.getByTestId("parent-none")).toHaveAttribute("aria-checked", "false");
  await page.getByTestId("parent-none").click();
  await expect.poll(parent, { timeout: 10_000 }).toBeNull();
  stream.end();
});

test("status, priority and owner picks keep pick order; a panel status change made stale by another session is refused", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pick-scalar");
  const created = await createTask(state, board, "Scalar picks", { status: "Queued" });
  const ref = `${board}#${created.item.number}`;
  const { holdNext, answered, requested } = await pickerRoutes(page);
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, board, created.item.number);
  const item = async (): Promise<{ priority: string; status_id: string }> => (await rpc(state, "get_item", { item: ref })).item;
  const statusId = async (name: string): Promise<string> => ((await rpc(state, "get_board", { board })).task_statuses as Array<{ id: string; name: string }>).find((status) => status.name === name)?.id ?? "";
  const panel = itemPanel(page);

  // The panel allows one write. A new choice becomes available after the answer.
  let release = holdNext((method, params) => method === "update_item" && params.priority === "high");
  const priorityBase = requested("update_item");
  await panel.getByTestId("labels-edit").focus();
  await page.keyboard.press("p");
  await page.getByTestId("priority-high").click();
  await heldAlone(page, requested, "update_item", priorityBase);
  await expect(page.getByTestId("priority-low")).toBeDisabled();
  release();
  await expect(page.getByTestId("priority-menu")).toHaveCount(0);
  await panel.getByTestId("item-priority").click();
  await page.getByTestId("priority-low").click();
  await expect(page.getByTestId("priority-menu")).toHaveCount(0);
  expect((await item()).priority).toBe("low");

  // A panel status pick, held while another session moves the task: refused (the newer move stays), and said so.
  release = holdNext((method) => method === "move_item");
  const staleMove = requested("move_item");
  const reads = requested("get_item");
  await panel.getByTestId("status-edit").click();
  await page.getByTestId("status-option").filter({ hasText: "In Progress" }).click();
  await heldAlone(page, requested, "move_item", staleMove);
  await moveItem(state, ref, "Done");
  const refresh = holdNext((method, params) => method === "get_item" && params.item === created.item.id);
  release();
  try {
    await expect.poll(() => requested("get_item")).toBeGreaterThan(reads);
    await expect(page.getByTestId("status-menu")).toContainText("Saving");
    await expect(panel.getByTestId("item-priority")).toBeDisabled();
    await expect(panel.getByTestId("property-error")).toContainText("Change not saved");
  } finally {
    refresh();
  }
  await expect(panel.getByTestId("property-error")).toContainText("Change not saved");
  expect((await item()).status_id).toBe(await statusId("Done"));
  await expect(panel.getByTestId("status-edit")).toContainText("Done");
  await page.keyboard.press("Escape");
  await panel.getByTestId("item-priority").click();
  await page.getByTestId("priority-high").click();
  await expect.poll(async () => (await item()).priority).toBe("high");
  stream.end();

  // Card status picks (`S`), the first held: the second waits its turn, and the last pick (Queued) is kept.
  await panel.getByTestId("item-close").click();
  await expect(panel).toHaveCount(0);
  const card = page.locator(`article.card[data-ref="${ref}"]`);
  release = holdNext((method) => method === "move_item");
  const moves = answered("move_item");
  const moveBase = requested("move_item");
  await itemShowsLatest(state, ref, card);
  await card.focus();
  await page.keyboard.press("s");
  await page.getByTestId("status-option").filter({ hasText: "In Progress" }).click();
  await card.focus();
  await page.keyboard.press("s");
  await page.getByTestId("status-option").filter({ hasText: "Queued" }).click();
  await heldAlone(page, requested, "move_item", moveBase);
  release();
  await expect.poll(() => answered("move_item"), { timeout: 10_000 }).toBe(moves + 2);
  expect((await item()).status_id).toBe(await statusId("Queued"));
  await expect(page.getByTestId("toast")).toHaveCount(0);

  // Card owner picks (`A`), the first held: "Assign to me", then "No owner". The second waits its turn
  // (its `if_owner` is the first pick, not the owner shown before it), so the last pick is kept.
  release = holdNext((method, params) => method === "set_owner" && params.owner === state.agent.id);
  const owners = answered("set_owner");
  const ownerBase = requested("set_owner");
  const pickOwner = async (testid: "owner-me" | "owner-none"): Promise<void> => {
    await card.focus();
    await page.keyboard.press("a");
    await expect(page.getByTestId("owner-menu")).toBeVisible();
    await page.getByTestId(testid).click();
    await expect(page.getByTestId("owner-menu")).toHaveCount(0);
  };
  await itemShowsLatest(state, ref, card);
  await pickOwner("owner-me");
  await pickOwner("owner-none");
  await heldAlone(page, requested, "set_owner", ownerBase);
  expect(answered("set_owner")).toBe(owners);
  release();
  await expect.poll(() => answered("set_owner"), { timeout: 10_000 }).toBe(owners + 2);
  expect((await rpc(state, "get_item", { item: ref })).item.owner ?? null).toBeNull();
  await expect(page.getByTestId("toast")).toHaveCount(0);
});

test("panel properties wait for earlier card choices", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "card-pick-order");
  await rpc(state, "create_label", { board, name: "Check" });
  const { item } = await createTask(state, board, "Order property edits");
  const ref = `${board}#${item.number}`;
  await openBoard(page, state, board);
  const card = page.locator(`article.card[data-ref="${ref}"]`);
  const { holdNext, requested } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "update_item" && params.add_labels !== undefined);
  const panel = itemPanel(page);
  const priority = panel.getByTestId("item-priority");
  try {
    await card.focus();
    await page.keyboard.press("l");
    await page.getByTestId("labels-menu").getByTestId("label-option").click();
    await expect.poll(() => requested("update_item")).toBe(1);
    await page.keyboard.press("Escape");
    await card.focus();
    await page.keyboard.press("p");
    await page.getByTestId("priority-high").click();
    await card.click();
    await expect(priority).toBeDisabled();
    await expect(panel.getByTestId("item-fields")).toContainText("Saving");
    await priority.dispatchEvent("click");
    await expect(page.getByTestId("priority-menu")).toHaveCount(0);
  } finally {
    release();
  }
  await expect(priority).toHaveAccessibleName("Priority: High");
  await priority.click();
  await page.getByTestId("priority-low").click();
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.priority).toBe("low");
});

test("Set parent waits for a card property pick", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "parent-wait");
  const { item } = await createTask(state, board, "Wait for a card pick");
  await openBoard(page, state, board);
  const card = page.locator(`article.card[data-ref="${board}#${item.number}"]`);
  const { holdNext, requested } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "update_item" && params.priority === "high");
  const menu = page.getByTestId("item-actions-menu");
  const parent = menu.getByTestId("action-parent");
  try {
    await card.focus();
    await page.keyboard.press("p");
    await page.getByTestId("priority-high").click();
    await expect.poll(() => requested("update_item")).toBe(1);
    await card.click();
    await itemPanel(page).getByTestId("item-actions").click();
    await expect(parent).toBeVisible();
    await expect(parent).toBeDisabled();
    await expect(parent).toContainText("Saving…");
    await parent.dispatchEvent("click");
    await expect(page.getByTestId("parent-menu")).toHaveCount(0);
  } finally {
    release();
  }
  await expect(parent).toBeEnabled();
  await parent.click();
  await expect(page.getByTestId("parent-menu")).toBeVisible();
});

test("an owner question survives a refresh and closes when the owner changes", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "owner-refresh");
  const owner = await newAgent(state, "refresh-owner");
  await joinBoard(state, board, owner);
  const { item } = await createTask(state, board, "Confirm the owner");
  await rpc(state, "set_owner", { item: item.id, owner: owner.agent.id }, owner);
  const refresh = await holdReload(page, item.id, { title: item.title });
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, board, item.number);
  const panel = itemPanel(page);
  await panel.getByTestId("owner-picker").click();
  await page.getByTestId("owner-me").click();
  const question = page.getByTestId("steal-confirm");
  await expect(question).toBeVisible();
  try {
    refresh.arm();
    stream.end();
    await expect(panel).toHaveAttribute("data-reloading", "true", { timeout: 15_000 });
    await expect(question).toBeVisible();
    await expect(question.getByTestId("steal-confirm-yes")).toBeDisabled();
  } finally {
    refresh.release();
  }
  await expect(question.getByTestId("steal-confirm-yes")).toBeEnabled();
  await rpc(state, "set_owner", { item: item.id, owner: state.agent.id, steal: true, if_owner: { id: owner.agent.id, name: owner.agent.name } });
  await expect(question).toHaveCount(0);
  await expect(panel.getByText("The owner changed while you were deciding.")).toBeVisible();
});

test("a held picker write can finish after the panel closes", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "label-after-close");
  const { label } = await rpc(state, "create_label", { board, name: "Check" });
  const { item } = await createTask(state, board, "Finish the label edit");
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const { holdNext, requested } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "update_item" && params.add_labels !== undefined);
  try {
    await panel.getByTestId("labels-edit").click();
    await page.getByTestId("labels-menu").getByTestId("label-option").click();
    await expect.poll(() => requested("update_item")).toBe(1);
    await panel.getByTestId("item-close").click();
    await expect(panel).toHaveCount(0);
  } finally {
    release();
  }
  await expect.poll(async () => (await rpc(state, "get_item", { item: item.id })).item.labels).toEqual([label.id]);
});

test("a grouped label applies after the property panel closes", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "grouped-label-after-close");
  const { item } = await createTask(state, board, "Finish creating the label");
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const menu = page.getByTestId("labels-menu");
  const { holdNext, requested } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "create_label" && params.name === "Area");
  try {
    await panel.getByTestId("labels-edit").click();
    await menu.getByRole("searchbox").fill("Area/Review");
    await menu.getByRole("menuitem", { name: "Create “Area/Review” (group/label)" }).click();
    await expect.poll(() => requested("create_label")).toBe(1);
    await panel.getByTestId("item-close").click();
    await expect(panel).toHaveCount(0);
  } finally {
    release();
  }
  await expect.poll(async () => {
    const current = (await rpc(state, "get_item", { item: item.id })).item;
    const { items } = await rpc(state, "list_labels", { board, limit: 500 });
    const catalog = items as Array<{ id: string; name: string }>;
    return catalog.filter((label) => current.labels?.includes(label.id)).map((label) => label.name);
  }).toEqual(["Review"]);
});

test("a held picker write cannot affect a task after a board move", async ({ page }) => {
  const state = readState();
  const intake = await createBoard(state, "pick-intake");
  const web = await createBoard(state, "pick-web");
  const { label } = await rpc(state, "create_label", { board: intake, name: "bug" });
  const { item } = await createTask(state, intake, "Route me");
  await openItem(page, state, intake, item.number);
  const { holdNext, requested, idle } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "update_item" && (params.add_labels as string[] | undefined)?.includes(label.id) === true);
  const panel = itemPanel(page);
  try {
    await panel.getByTestId("labels-edit").click();
    const choice = page.getByTestId("labels-menu").getByTestId("label-option");
    await choice.click();
    await expect.poll(() => requested("update_item")).toBe(1);
    await expect(choice).toBeDisabled();
    await expect(panel.getByTestId("project-edit")).toBeDisabled();
    await rpc(state, "move_item_board", { item: item.id, to_board: web });
    await expect(page).toHaveURL(new RegExp(`#/b/${web}/i/`));
    await expect(page.getByTestId("labels-menu")).toHaveCount(0);
  } finally {
    release();
  }
  await expect.poll(() => idle("update_item")).toBe(true);
  const after = (await rpc(state, "get_item", { item: item.id })).item;
  expect(after.board_id).not.toBe(item.board_id);
  expect(after.labels ?? []).toEqual([]);
  expect(requested("update_item")).toBe(1);
  await expect(page.getByText("Could not change the labels.")).toBeVisible();
});

test("a property refusal stays visible after the task follows a board move", async ({ page }) => {
  const state = readState();
  const intake = await createBoard(state, "refusal-intake");
  const web = await createBoard(state, "refusal-web");
  const mover = await newAgent(state, "refusal-mover");
  await joinBoard(state, intake, mover);
  await joinBoard(state, web, mover);
  await rpc(state, "create_label", { board: intake, name: "Check" });
  const { item } = await createTask(state, intake, "Follow the task", {}, mover);
  const { holdNext } = await pickerRoutes(page);
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, intake, item.number);
  const panel = itemPanel(page);
  const releaseRead = holdNext((method, params) => method === "get_item" && params.item === item.id);
  const notice = "Change not saved. The item changed meanwhile.";
  try {
    await rpc(state, "update_item", { item: item.id, priority: "high" }, mover);
    await panel.getByTestId("labels-edit").click();
    await page.getByTestId("labels-menu").getByTestId("label-option").click();
    await expect(panel.getByTestId("property-error")).toHaveText(notice);
    await expect(page).toHaveURL(new RegExp(`#/b/${intake}/i/`));

    await rpc(state, "move_item_board", { item: item.id, to_board: web }, mover);
    releaseRead();
    await expect(page).toHaveURL(new RegExp(`#/b/${web}/i/`));
    await expect(panel.getByTestId("item-title")).toHaveText(item.title);
    await expect(panel.getByTestId("property-error")).toHaveCount(0);
    await expect(page.getByRole("alert").filter({ hasText: notice })).toBeVisible();
  } finally {
    releaseRead();
    stream.end();
  }
});

test("property shortcuts: S, L and Shift P on the focused card, I on the hovered one; ignored while typing; a card never takes another's item", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "prop-keys");
  await rpc(state, "create_label", { board, name: "bug" });
  const owner = await newAgent(state, "prop-keys-owner");
  await joinBoard(state, board, owner);
  const theirs = await createTask(state, board, "Owned by another agent");
  const theirsRef = `${board}#${theirs.item.number}`;
  await rpc(state, "set_owner", { item: theirsRef, owner: owner.agent.id }, owner);
  const created = await createTask(state, board, "Key me");
  const ref = `${board}#${created.item.number}`;
  const item = async () => (await rpc(state, "get_item", { item: ref })).item as { status_id: string; labels?: string[]; owner?: { id: string } };
  const before = (await item()).status_id;
  await openBoard(page, state, board);
  const card = page.locator(`article.card[data-ref="${ref}"]`);

  // S: the status menu, its current status checked; a pick moves the card and focus stays on it.
  await card.focus();
  await page.keyboard.press("s");
  const status = page.getByTestId("status-menu");
  await expect(status.locator('[role="menuitemradio"][aria-checked="true"]')).toBeFocused();
  await status.locator('[data-testid="status-option"][aria-checked="false"]').first().click();
  await expect(status).toHaveCount(0);
  await expect.poll(async () => (await item()).status_id).not.toBe(before);
  await expect(card).toBeFocused();

  // L: the labels menu; a pick keeps it open; Escape returns to the card.
  await page.keyboard.press("l");
  const labels = page.getByTestId("labels-menu");
  await labels.getByTestId("label-option").filter({ hasText: "bug" }).click();
  await expect.poll(async () => (await item()).labels?.length ?? 0).toBe(1);
  await page.keyboard.press("Escape");
  await expect(labels).toHaveCount(0);
  await expect(card).toBeFocused();

  // Shift P: the project menu (P alone is priority).
  await page.keyboard.press("Shift+P");
  await expect(page.getByTestId("project-menu")).toBeVisible();
  await expect(page.getByTestId("priority-menu")).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("project-menu")).toHaveCount(0);

  // Typing in a field: the keys are text.
  const search = page.getByTestId("board-search");
  await search.focus();
  await page.keyboard.type("sl");
  await expect(page.locator('[data-testid="status-menu"], [data-testid="labels-menu"]')).toHaveCount(0);
  await search.fill("");

  // I on the hovered card (focus elsewhere): assigned to me.
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await card.hover();
  await page.keyboard.press("i");
  await expect.poll(async () => (await item()).owner?.id).toBe(state.agent.id);

  // The owner guard (if_owner, the owner as shown): I on another agent's card is refused, never a take-over.
  await page.locator(`article.card[data-ref="${theirsRef}"]`).focus();
  await page.keyboard.press("i");
  await expect(page.locator('[data-testid="toast"]')).toContainText(`Someone else owns ${theirsRef} now. Open the task to take it over.`);
  expect((await rpc(state, "get_item", { item: theirsRef })).item.owner?.id).toBe(owner.agent.id);
  // The refused write's 409 is the browser's own log line.
  expect(errors.filter((error) => !error.includes("409"))).toEqual([]);
});

test("activity: a run of events between comments collapses into a group that opens from the keyboard, stays open after a reload, and folds A to B to A in the net view", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "feed-groups");
  const created = await createTask(state, board, "Busy task");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "add_comment", { item: ref, body: "Starting." });
  await rpc(state, "update_item", { item: ref, priority: "high" });
  await rpc(state, "update_item", { item: ref, title: "Busy task, renamed" });
  await rpc(state, "update_item", { item: ref, priority: "none" });
  await rpc(state, "add_comment", { item: ref, body: "Done." });
  await openItem(page, state, board, created.item.number);
  const feed = itemPanel(page).getByTestId("feed");
  const group = feed.getByTestId("feed-group");
  await expect(group).toHaveCount(1);
  const toggle = group.getByTestId("feed-group-toggle");
  await expect(toggle).toHaveText("Show 3 events: changed priority and title");
  await expect(toggle).toHaveAttribute("aria-expanded", "false");
  // The creation and both comments stay rows; the three changes are inside the group.
  await expect(feed.locator(":scope > [data-testid='history-entry']")).toHaveCount(1);
  await expect(feed.locator(":scope > [data-testid='comment']")).toHaveCount(2);

  await toggle.focus();
  await page.keyboard.press("Enter");
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  await expect(toggle).toHaveText("Hide 3 events: changed priority and title");
  await expect(group.getByTestId("history-entry")).toHaveCount(3);
  // The net view: none → high → none, by one actor within 10 minutes, reads as no net change.
  await group.getByTestId("feed-group-net").check();
  await expect(group.getByTestId("feed-noop")).toContainText("made no net change to priority");
  await expect(group.getByTestId("history-entry")).toHaveCount(1);

  // Remembered for this viewer: open (and the net view) after a reload.
  await page.reload();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(itemPanel(page).getByTestId("feed-group-toggle")).toHaveAttribute("aria-expanded", "true");
  await expect(itemPanel(page).getByTestId("feed-noop")).toHaveCount(1);
  await itemPanel(page).getByTestId("feed-group-net").uncheck();
  await itemPanel(page).getByTestId("feed-group-toggle").press("Space");
  await expect(itemPanel(page).getByTestId("feed-group-toggle")).toHaveAttribute("aria-expanded", "false");
  await expect(itemPanel(page).getByTestId("feed-group").getByTestId("history-entry")).toHaveCount(0);
});

test("activity: each actor shows a person or agent badge, its delegate parent, harness, presence and the client surface", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "actor-tags");
  const lead = await newAgent(state, "tag-lead");
  const worker = (await adminRpc(state.socket, "register_agent", { name: uniqueSlug("tag-worker"), kind: "agent", parent: lead.agent.name, harness: "codex" })) as Credential;
  await joinBoard(state, board, worker);
  const created = await createTask(state, board, "Tagged");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "add_comment", { item: ref, body: "From a worker." }, worker);
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);

  // The creation, by the signed-in person over the API (the e2e helper names no client).
  const creation = panel.locator('[data-testid="history-entry"][data-kind="item_created"] [data-testid="actor-tag"]');
  await expect(creation.locator(".actor-kind")).toHaveText("person");
  await expect(creation.getByTestId("actor-via")).toHaveText("via api");
  // A history row has the actor's presence dot, named in words (not color alone).
  const dot = panel.locator('[data-testid="history-entry"][data-kind="item_created"] [data-testid="presence-dot"]');
  await expect(dot).toHaveAttribute("aria-label", /^@.+: .+/);
  // The worker's comment: an agent badge, its parent and its harness, all as visible text (no native title).
  const work = panel.locator('[data-testid="comment"]').filter({ hasText: "From a worker." }).getByTestId("actor-tag");
  await expect(work.locator(".actor-kind")).toHaveText("agent");
  await expect(work).toContainText(`delegate of @${lead.agent.name}`);
  await expect(work.getByTestId("actor-via")).toHaveText("via api");
  await expect(work.getByTestId("actor-harness")).toHaveText("on codex");
  await expect(work).not.toHaveAttribute("title");
  // The hover card: Enter opens it as a dialog that takes focus; Esc gives focus back.
  const card = page.getByTestId("actor-card");
  await work.focus();
  await page.keyboard.press("Enter");
  await expect(card).toHaveAttribute("role", "dialog");
  // Focus moves to its Close button, so Tab stays inside the card.
  await expect(card.getByTestId("actor-card-close")).toBeFocused();
  await expect(card).toHaveAttribute("aria-label", `@${worker.agent.name}`);
  await expect(card.getByTestId("actor-card-presence")).not.toHaveText("");
  await expect(card.getByTestId("actor-card-harness")).toHaveText("codex");
  await expect(card.getByTestId("actor-card-parent")).toHaveText(`@${lead.agent.name}`);
  await expect(card.getByTestId("actor-card-via")).toHaveText("api");
  await page.keyboard.press("Escape");
  await expect(card).toHaveCount(0);
  await expect(work).toBeFocused();
  await expect(panel).toBeVisible();
  // A hover shows it as a preview that leaves focus where it was; the pointer can rest on it, and leaving closes it.
  await panel.locator('[data-testid="comment-text"]').focus();
  await work.hover();
  await expect(card).toBeVisible();
  await expect(card).not.toHaveAttribute("role", "dialog");
  await expect(panel.locator('[data-testid="comment-text"]')).toBeFocused();
  await card.hover();
  // The pointer rests on the card for longer than the close delay: the card stays open.
  await page.waitForTimeout(2 * ACTOR_CARD_CLOSE_MS);
  await expect(card).toBeVisible();
  await page.mouse.move(0, 0);
  await expect(card).toHaveCount(0);
  // A comment from this page records the web UI.
  await panel.locator('[data-testid="comment-text"]').fill("From the page.");
  await panel.locator('[data-testid="comment-post"]').click();
  const mine = panel.locator('[data-testid="comment"]').filter({ hasText: "From the page." }).getByTestId("actor-tag");
  await expect(mine.getByTestId("actor-via")).toHaveText("via web");
  await expect(mine.locator(".actor-kind")).toHaveText("person");
});

test("a held estimate write keeps its menu open and disables every property", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "busy-estimate");
  await rpc(state, "update_board", { board, estimate_scale: "linear" });
  const { item } = await createTask(state, board, "One estimate at a time");
  const ref = `${board}#${item.number}`;
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const { holdNext, requested } = await pickerRoutes(page);
  const release = holdNext((method, params) => method === "update_item" && params.estimate === 2);
  const menu = page.getByTestId("estimate-menu");
  try {
    await panel.getByTestId("item-estimate").click();
    const two = menu.getByRole("menuitemradio", { name: "2", exact: true });
    await two.focus();
    await page.keyboard.press("Enter");
    await expect.poll(() => requested("update_item")).toBe(1);
    await expect(menu).toContainText("Saving");
    await expect(two).toBeFocused();
    await expect(two).toBeDisabled();
    for (const row of ["status-edit", "item-priority", "owner-picker", "labels-edit", "project-edit", "item-due", "subscriber-picker"]) {
      await expect(panel.getByTestId(row)).toBeDisabled();
    }
    await expect(panel.getByTestId("item-actions")).toBeDisabled();
    await page.keyboard.press("Enter");
    await frames(page);
    expect(requested("update_item")).toBe(1);
  } finally {
    release();
  }
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.estimate).toBe(2);
  await expect(menu).toHaveCount(0);
  await expect(panel.getByTestId("item-estimate")).toBeFocused();
});

test("the first due date pick uses its click version and keeps a newer edit", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "due-click-version");
  const { item } = await createTask(state, board, "Keep the newer date");
  const ref = `${board}#${item.number}`;
  const newer = "2031-02-11";
  let held!: () => void;
  const gate = new Promise<void>((resolve) => { held = resolve; });
  let moduleRequested = false;
  let version: number | undefined;
  await page.route(/\/assets\/lazy-[\w-]+\.js$/, async (route) => {
    moduleRequested = true;
    await gate;
    await route.continue();
  });
  await routeRpc(page, async (method, params) => {
    if (method !== "update_item" || params.due !== "2030-02-10") return false;
    version = params.if_version as number;
    await gate;
    return false;
  });
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const old = (await rpc(state, "get_item", { item: ref })).item.version;
  try {
    await panel.getByTestId("item-due").click();
    const input = page.getByTestId("due-input");
    await input.fill("2030-02-10");
    await input.press("Enter");
    await expect.poll(() => moduleRequested || version !== undefined).toBe(true);
    await rpc(state, "update_item", { item: ref, due: newer });
    await expect(panel.getByTestId("item-due")).toContainText("Feb 11, 2031");
  } finally {
    held();
  }
  await expect.poll(() => version).toBe(old);
  await expect(panel.getByTestId("property-error")).toContainText("changed meanwhile");
  expect((await rpc(state, "get_item", { item: ref })).item.due).toBe(newer);
});

test("due dates: Shift D, typed and grid picks, the card date and its marks, history, clear", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "due-dates");
  const created = await createTask(state, board, "Dated");
  const ref = `${board}#${created.item.number}`;
  // The next Friday from the browser's local today (never today), as the picker reads "fri".
  const iso = (d: Date): string => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
  const friday = await page.evaluate(() => {
    const d = new Date();
    d.setDate(d.getDate() + ((5 - d.getDay() + 7) % 7 || 7));
    return [d.getFullYear(), d.getMonth(), d.getDate()];
  });
  const fri = iso(new Date(friday[0], friday[1], friday[2]));
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const button = panel.getByTestId("item-due");
  await expect(button).toContainText("Set due date");

  // Focusing the due button loads the picker, so Enter opens it with no loading line.
  await button.focus();
  const chunk = (): Promise<string | undefined> =>
    page.evaluate(() => performance.getEntriesByType("resource").find((entry) => /\/DuePicker-[\w-]+\.js$/.test(new URL(entry.name).pathname))?.name);
  await expect.poll(chunk, { message: "focusing the due button loads the picker's chunk" }).toBeDefined();
  await page.evaluate(async (url) => {
    await import(url);
    await new Promise((settled) => requestAnimationFrame(() => setTimeout(settled)));
  }, (await chunk()) as string);
  await page.evaluate(() => {
    document.addEventListener(
      "keydown",
      () =>
        requestAnimationFrame(() => {
          const row = document.querySelector('[data-testid="item-due"]')?.closest(".due-property");
          const shown = row?.querySelector('[data-testid="lazy-loading"]') ? "loading" : document.querySelector('[data-testid="due-picker"]') ? "picker" : "nothing";
          document.body.dataset.dueFirstFrame = shown;
        }),
      { capture: true, once: true },
    );
  });
  await page.keyboard.press("Enter");
  await expect(page.locator("body")).toHaveAttribute("data-due-first-frame", "picker");
  await expect(page.getByTestId("due-input")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("due-popover")).toHaveCount(0);
  await expect(button).toBeFocused();

  // Shift D opens the picker; "fri" and Enter set the date; focus returns to the row.
  await panel.click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("Shift+D");
  const input = page.getByTestId("due-input");
  await expect(input).toBeFocused();
  await input.fill("fri");
  await expect(page.getByTestId("due-input-result")).toContainText("Friday");
  await input.press("Enter");
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.due).toBe(fri);
  await expect(page.getByTestId("due-popover")).toHaveCount(0);
  await expect(button).toBeFocused();
  const cardDate = page.locator(`article.card[data-ref="${ref}"] [data-testid="card-due"]`);
  await expect(cardDate).toHaveAttribute("data-mark", "soon");
  await openFeedGroups(page);
  await expect(panel.locator('[data-testid="history-entry"][data-kind="item_updated"]').filter({ hasText: `due none → ${fri}` })).toHaveCount(1);

  // The month grid from the keyboard: down from the field, one day right, Enter.
  await button.click();
  await page.getByTestId("due-input").press("ArrowDown");
  await expect(page.locator(`[data-testid="due-grid"] [data-date="${fri}"]`)).toBeFocused();
  await page.keyboard.press("ArrowRight");
  await page.keyboard.press("Enter");
  const saturday = new Date(friday[0], friday[1], friday[2] + 1);
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.due).toBe(iso(saturday));

  // A past date is overdue on the card and the row; Clear removes it.
  await rpc(state, "update_item", { item: ref, due: "2000-01-01" });
  await expect(cardDate).toHaveAttribute("data-mark", "overdue");
  await expect(cardDate).toContainText("Jan 1, 2000");
  await expect(button).toHaveAttribute("data-mark", "overdue");
  await button.click();
  await page.getByTestId("due-clear").click();
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.due).toBeUndefined();
  await expect(cardDate).toHaveCount(0);
  await expect(button).toContainText("Set due date");
});

// Escape, an outside press or focus leaving the due row cancels a pending open.
// Focus returns to the due-date button unless it moved to another control.
// A cancelled open never shows the picker when the chunk arrives.
test("Escape dismisses the focused date picker with a reference preview under the pointer", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "date-reference");
  const parent = await createTask(state, board, "Parent reference");
  const { item } = await createTask(state, board, "Task with a due date", { parent: parent.item.id });
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  await panel.getByTestId("item-parent").hover();
  await expect(page.getByTestId("task-reference-preview")).toBeVisible();
  await page.keyboard.press("Shift+D");
  await expect(page.getByTestId("due-input")).toBeFocused();
  await expect(page.getByTestId("task-reference-preview")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("due-popover")).toHaveCount(0);
  await expect(panel).toBeVisible();
});

test("field edit buttons receive Escape while a reference preview is open", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "field-preview");
  const parent = await createTask(state, board, "Parent reference");
  const { item } = await createTask(state, board, "Task with a field", { parent: parent.item.id });
  await rpc(state, "update_item", { item: item.id, set_fields: { brief: "Current value" } });
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const edit = panel.getByTestId("field-edit");
  const form = panel.getByTestId("field-edit-form");
  for (const button of ["field-save", "field-cancel"]) {
    await edit.hover();
    await edit.focus();
    await edit.press("Enter");
    await form.getByTestId("field-edit-value").fill("Unsaved value");
    await form.getByTestId(button).focus();
    await panel.getByTestId("item-parent").hover();
    await expect(form.getByTestId(button)).toBeFocused();
    await expect(page.getByTestId("task-reference-preview")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(form).toHaveCount(0);
    await expect(edit).toBeFocused();
    await expect(panel.getByTestId("field-value")).toHaveText("Current value");
  }
});

test("an open date picker follows a refreshed date and keeps typed text", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "date-refresh");
  const { item } = await createTask(state, board, "Refresh a date");
  await rpc(state, "update_item", { item: item.id, due: "2030-03-12" });
  const refresh = await holdReload(page, item.id, { title: item.title });
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, board, item.number);
  const row = itemPanel(page).getByTestId("item-due");
  await row.click();
  const picker = page.getByTestId("due-popover");
  const field = picker.getByTestId("due-input");
  const grid = picker.getByTestId("due-grid");
  await expect(grid).toHaveAccessibleName("March 2030");
  await field.fill("in 2w");

  try {
    await rpc(state, "update_item", { item: item.id, due: "2030-04-18" });
    refresh.arm();
    stream.end();
    await refresh.hit;
    await expect(field).toHaveValue("in 2w");
    await expect(row).toBeDisabled();
  } finally {
    refresh.release();
  }
  await expect(grid).toHaveAccessibleName("April 2030");
  await expect(grid.locator('[aria-selected="true"] button')).toHaveAttribute("data-date", "2030-04-18");
  await expect(field).toHaveValue("in 2w");
  await expect(field).toBeFocused();
});

test("due dates: Escape, a press outside, a blur or a Tab out cancels a picker that is still loading", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "due-pending");
  const created = await createTask(state, board, "Dated later");
  let release = (): void => undefined;
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route(/\/DuePicker-[\w-]+\.js$/, async (route) => {
    await held;
    await route.continue();
  });
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const due = panel.getByTestId("item-due");
  const loading = panel.locator('.due-property [data-testid="lazy-loading"]');
  // Lets the open settle for one frame before a focus change.
  const settle = (): Promise<unknown> => page.evaluate(() => new Promise((done) => requestAnimationFrame(() => setTimeout(done))));

  // Escape: the open is cancelled and the item panel stays.
  await panel.click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(loading).toHaveCount(0);
  await expect(panel).toBeVisible();

  // A press on blank space cancels the open and returns focus to the due-date button.
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  await panel.click({ position: { x: 5, y: 5 } });
  await expect(loading).toHaveCount(0);
  await expect(due).toBeFocused();

  // A press on another control cancels the open and leaves the focus on that control.
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  const comment = panel.locator('[data-testid="comment-text"]');
  await comment.click();
  await expect(loading).toHaveCount(0);
  await expect(comment).toBeFocused();
  await due.focus();

  // A blur with no new focus target cancels the open and returns focus to the due-date button.
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  await settle();
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await expect(loading).toHaveCount(0);
  await expect(due).toBeFocused();

  // A focus loss that leaves the focus in the due row does not cancel the open.
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  await settle();
  await page.evaluate(() => (document.activeElement as HTMLElement).dispatchEvent(new FocusEvent("focusout", { bubbles: true, relatedTarget: null })));
  await page.evaluate(() => new Promise((settled) => setTimeout(settled, 50)));
  await expect(loading).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(loading).toHaveCount(0);
  await expect(due).toBeFocused();

  // A Tab out of the due row: the open is cancelled and the focus stays where Tab put it.
  await page.keyboard.press("Shift+D");
  await expect(loading).toBeVisible();
  await page.keyboard.press("Tab");
  await expect(loading).toHaveCount(0);
  const tabbed = await page.evaluate(() => {
    const at = document.activeElement;
    at?.setAttribute("data-tabbed", "");
    return at !== null && at !== document.body && at.closest('.due-property') === null;
  });
  expect(tabbed, "Tab put the focus outside the due row").toBe(true);

  // The chunk arrives: no picker opens and nothing takes the focus.
  const arrived = page.waitForResponse((response) => /\/DuePicker-[\w-]+\.js$/.test(new URL(response.url()).pathname));
  release();
  await arrived;
  await page.evaluate(() => new Promise((settled) => requestAnimationFrame(() => setTimeout(settled, 200))));
  await expect(page.getByTestId("due-popover")).toHaveCount(0);
  await expect(panel).toBeVisible();
  await expect(page.locator("[data-tabbed]")).toBeFocused();
});

// A failed picker load shows Retry in the due row. Escape on Retry cancels the open and the focus goes
// back to the due-date button; a picker that Retry opened gives the focus back to that button too.
test("due dates: after a failed picker load, the focus goes back to the due-date button", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "due-retry");
  const created = await createTask(state, board, "Dated retry");
  let fail = true;
  await page.route(/\/DuePicker-[\w-]+\.js$/, (route) => (fail ? route.abort() : route.continue()));
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const due = panel.getByTestId("item-due");
  const retry = panel.locator('.due-property [data-testid="lazy-retry"]');

  // Escape on Retry: the open is cancelled, the item panel stays and the due-date button has the focus.
  await panel.click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("Shift+D");
  await expect(retry).toBeVisible();
  await retry.focus();
  await page.keyboard.press("Escape");
  await expect(retry).toHaveCount(0);
  await expect(panel).toBeVisible();
  await expect(due).toBeFocused();

  // Retry loads the picker: when it closes, the due-date button has the focus.
  await page.keyboard.press("Shift+D");
  await expect(retry).toBeVisible();
  fail = false;
  await retry.click();
  await expect(page.getByTestId("due-popover")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("due-popover")).toHaveCount(0);
  await expect(due).toBeFocused();
});

test("estimates: the settings scale, the panel row, the card text and history; a value off the scale shows its points; off hides them", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "estimates");
  const created = await createTask(state, board, "Sized");
  const ref = `${board}#${created.item.number}`;
  // An admin picks the T-shirt scale in board settings.
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${encodeURIComponent(board)}/settings`);
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-editable", "true", { timeout: 15_000 });
  await page.locator('[data-testid="general-estimate-scale"]').selectOption("tshirt");
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  expect((await rpc(state, "get_board", { board })).board.estimate_scale).toBe("tshirt");

  // The panel's Estimate row: M from the keyboard.
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const picker = panel.getByTestId("item-estimate");
  await expect(picker).toHaveText("Set estimate");
  await picker.press("Enter");
  await expect(page.getByTestId("estimate-menu")).toBeVisible();
  for (let i = 0; i < 3; i += 1) await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.estimate).toBe(3);
  await expect(picker).toHaveText("M");
  // The select was disabled for the write; focus comes back to it.
  await expect(picker).toBeFocused();
  const cardText = page.locator(`article.card[data-ref="${ref}"] [data-testid="card-estimate"]`);
  await expect(cardText).toHaveText("Estimate M");
  await openFeedGroups(page);
  await expect(panel.locator('[data-testid="history-entry"][data-kind="item_updated"]').filter({ hasText: "estimate none → 3" })).toHaveCount(1);

  // Another scale keeps the value: 3 is off the exponential scale, so it shows its points.
  await rpc(state, "update_board", { board, estimate_scale: "exponential" });
  await expect(cardText).toHaveText("Estimate 3");
  await expect(picker).toHaveText("3 (off the scale)");
  // Turning the scale off also closes an open picker while keeping the saved estimate.
  await picker.click();
  const menu = page.getByTestId("estimate-menu");
  await expect(menu.getByRole("menuitemradio", { name: "No estimate" })).toBeVisible();
  await rpc(state, "update_board", { board, estimate_scale: "off" });
  await expect(picker).toHaveCount(0);
  await expect(menu).toHaveCount(0);
  await expect(cardText).toHaveCount(0);
  expect((await rpc(state, "get_item", { item: ref })).item.estimate).toBe(3);
  await rpc(state, "update_board", { board, estimate_scale: "tshirt" });
  await expect(picker).toHaveText("M");
  await expect(menu).toHaveCount(0);


});

test("a deleted item closes its panel with a notice", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "item-delete");
  const created = await createTask(state, board, "Delete me");
  await openItem(page, state, board, created.item.number);
  await rpc(state, "delete_item", { item: `${board}#${created.item.number}` });
  await expect(itemPanel(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="toast"]')).toContainText(`${board}#${created.item.number} was deleted.`);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
});

test("the drop-message prompt (off by default) sends move_item's message", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "dropmsg");
  const first = await createTask(state, board, "Prompt me", { status: "Backlog" });
  const second = await createTask(state, board, "No prompt", { status: "Backlog" });
  await openBoard(page, state, board);

  // Off by default: a drop moves at once, without a message.
  await page.locator('[data-testid="settings-toggle"]').click();
  await expect(page.locator('[data-testid="setting-drop-message"]')).not.toBeChecked();
  await page.locator('[data-testid="settings-toggle"]').click();
  await dragCard(page, `${board}#${second.item.number}`, "Queued");
  await expect(column(page, "Queued").locator(`article.card[data-ref="${board}#${second.item.number}"]`)).toBeVisible();
  await expect(page.locator('[data-testid="drop-message"]')).toHaveCount(0);

  // On: the drop asks, and the message lands in the item's history.
  await page.locator('[data-testid="settings-toggle"]').click();
  await page.locator('[data-testid="setting-drop-message"]').check();
  await page.locator('[data-testid="settings-toggle"]').click();
  await dragCard(page, `${board}#${first.item.number}`, "In Review");
  const dialog = page.locator('[data-testid="drop-message"]');
  await expect(dialog).toBeVisible();
  await expect(dialog).toContainText("In Review");
  await dialog.locator('[data-testid="drop-message-text"]').fill("Ready for review: tests pass.");
  await dialog.locator('[data-testid="drop-message-move"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(column(page, "In Review").locator(`article.card[data-ref="${board}#${first.item.number}"]`)).toBeVisible();
  await expect
    .poll(async () => (await history(state, `${board}#${first.item.number}`)).filter((e) => e.kind === "item_moved").map((e) => e.data.message))
    .toEqual(["Ready for review: tests pass."]);
  // The first move carried none.
  expect((await history(state, `${board}#${second.item.number}`)).filter((e) => e.kind === "item_moved").map((e) => e.data.message)).toEqual([undefined]);

  // The setting is kept per viewer, across reloads; Cancel leaves the card.
  await page.reload();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await page.locator('[data-testid="settings-toggle"]').click();
  await expect(page.locator('[data-testid="setting-drop-message"]')).toBeChecked();
  await page.locator('[data-testid="settings-toggle"]').click();
  await dragCard(page, `${board}#${first.item.number}`, "Done");
  await dialog.locator('[data-testid="drop-message-cancel"]').click();
  await expect(dialog).toHaveCount(0);
  await expect(column(page, "In Review").locator(`article.card[data-ref="${board}#${first.item.number}"]`)).toBeVisible();
  expect((await rpc(state, "get_item", { item: `${board}#${first.item.number}` })).item.version).toBe(2);
});

test("the sign-in prompt keeps its keys while a move message is pending", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "drop-sign-in");
  const { item } = await createTask(state, board, "Stay in Backlog");
  const other = await newAgent(state, "drop-sign-in-other", "human");
  const ref = `${board}#${item.number}`;
  await openBoard(page, state, board);
  await page.getByTestId("settings-toggle").click();
  await page.getByTestId("setting-drop-message").check();
  await page.getByTestId("settings-toggle").click();
  await expect(page.locator('[data-dnd-ready="true"]')).toHaveCount(1);
  await dragCard(page, ref, "Queued");
  const field = page.getByTestId("drop-message-text");
  await expect(field).toBeFocused();

  let moves = 0;
  page.on("request", (request) => {
    if (request.method() === "POST" && request.url().endsWith("/api/v1/rpc") &&
        request.postDataJSON()?.method === "move_item") moves += 1;
  });
  await page.evaluate((token) => { location.hash = `#token=${encodeURIComponent(token)}`; }, other.token);
  const stay = page.getByTestId("token-switch-stay");
  await expect(stay).toBeFocused();
  await page.keyboard.press("Control+Enter");
  if (await stay.isVisible()) await page.keyboard.press("Enter");
  await expect(page.getByTestId("token-switch")).toHaveCount(0);
  await expect(field).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("drop-message")).toHaveCount(0);
  expect(moves).toBe(0);
  expect((await rpc(state, "get_item", { item: ref })).item.version).toBe(item.version);
});

test("admins edit the instructions: rendered markdown, a version bump, and a clean conflict", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "instr-edit", { instructions: "# Process\n\nClaim first." });
  const other = await newAgent(state, "instr-other");
  await joinBoard(state, board, other);
  // Instructions are admin-only (board roles): make the second writer an admin.
  await rpc(state, "set_member_role", { board, agent: other.agent.name, role: "admin" });
  await openBoard(page, state, board);
  await page.locator('[data-testid="instructions-toggle"]').click();
  const panel = page.locator('[data-testid="instructions-panel"]');
  await expect(panel.locator('[data-testid="instructions-text"] h3')).toHaveText("Process");

  // The header keeps the read view; its Edit opens the editor on the settings page.
  await panel.locator('[data-testid="instructions-edit"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings/instructions$`));
  const section = page.locator('[data-testid="settings-instructions"]');
  await section.locator('[data-testid="settings-instructions-edit"]').click();
  await expect(section.locator('[data-testid="instructions-editor"]')).toHaveValue("# Process\n\nClaim first.");
  await section.locator('[data-testid="instructions-editor"]').fill("# Process\n\n1. Claim first.\n2. Move with a **message**.");
  await section.locator('[data-testid="instructions-save"]').click();
  await expect(section.locator('[data-testid="instructions-version"]')).toHaveText("Version 2");
  await expect(section.locator('[data-testid="instructions-text"] li strong')).toHaveText("message");
  const saved = (await rpc(state, "get_board", { board })).board;
  expect(saved.instructions_version).toBe(2);
  expect(saved.instructions).toBe("# Process\n\n1. Claim first.\n2. Move with a **message**.");

  // A change landing while editing: the save shows the newer text and keeps the draft.
  await section.locator('[data-testid="settings-instructions-edit"]').click();
  await section.locator('[data-testid="instructions-editor"]').fill("My process");
  await rpc(state, "update_board", { board, instructions: "Their process" }, other);
  await expect(section.locator('[data-testid="instructions-newer"]')).toContainText("version 3");
  await section.locator('[data-testid="instructions-save"]').click();
  await expect(section.locator('[data-testid="instructions-conflict"]')).toContainText("Their process");
  const conflict = section.getByTestId("instructions-conflict");
  const gap = await conflict.evaluate((node) => getComputedStyle(node).getPropertyValue("--space-inline").trim());
  await expect(conflict).toHaveCSS("margin-bottom", gap);
  await expect(section.locator('[data-testid="instructions-editor"]')).toHaveValue("My process");
  expect((await rpc(state, "get_board", { board })).board.instructions).toBe("Their process");
  await section.locator('[data-testid="instructions-save"]').click();
  await expect(section.locator('[data-testid="instructions-version"]')).toHaveText("Version 4");
  await expect(section.locator('[data-testid="instructions-text"]')).toHaveText("My process");
  expect((await rpc(state, "get_board", { board })).board.instructions_version).toBe(4);
});

test("an inbox message about an item opens that item's detail panel on its board", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "item-reader", "human");
  const commenter = await newAgent(state, "item-commenter");
  const board = await createBoard(state, "inbox-item");
  await joinBoard(state, board, commenter);
  const created = await createTask(state, board, "Subscribed item", { subscribers: [reader.agent.name] });
  // Comments reach only subscribers at `all` (the default level, `status`, hears status changes).
  await rpc(state, "set_subscription_level", { item: `${board}#${created.item.number}`, agent: reader.agent.name, level: "all" });
  await rpc(state, "mark_read", { all: true }, reader);
  await rpc(state, "add_comment", { item: `${board}#${created.item.number}`, body: "Have a look" }, commenter);

  // From the board picker: the link opens the board with the item.
  await authorize(page, state, reader);
  await page.goto(`${state.httpUrl}/#/`);
  const toggle = page.locator('[data-testid="inbox-toggle"]');
  await expect(toggle).toHaveAttribute("data-unread", "1", { timeout: 10_000 });
  await toggle.click();
  await page.locator('[data-testid="inbox-item"][data-topic="comment"]').click();
  const link = page.locator('[data-testid="inbox-ref"]');
  await expect(link).toHaveText(`Open ${board}#${created.item.number}`);
  await link.click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-item", String(created.item.number));
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText("Subscribed item");
  await expect(itemPanel(page).locator('[data-testid="comment-body"]')).toHaveText("Have a look");
  await expect(page.locator('[data-testid="inbox-panel"]')).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/i/${created.item.number}$`));
});

// ---- Data currency: gaps, resets, stale text and failed pages ----------------
// Routes stand in for the network: the board's event stream is held (a real
// gap: changes made meanwhile are never streamed) and then answered 410,
// which resets the board view; RPCs are held or failed to open the windows
// the panel must handle. No route logs a header or a body.

/** Opens a board's item without waiting for its stream (it may be held). */
async function openItemQuiet(page: Page, state: E2EState, board: string, number: number): Promise<void> {
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${number}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
}

type RpcRoute = Parameters<Parameters<Page["route"]>[1]>[0];

/** Routes the page's RPCs through `handle` (return false to let one pass). */
async function routeRpc(page: Page, handle: (method: string, params: Record<string, unknown>, route: RpcRoute) => Promise<boolean>): Promise<void> {
  await page.route(
    (url) => url.pathname === "/api/v1/rpc",
    async (route) => {
      const body = route.request().postDataJSON() as { method?: string; params?: Record<string, unknown> } | null;
      if (body?.method && (await handle(body.method, body.params ?? {}, route))) return;
      await route.continue();
    },
  );
}

test("after a stream gap and reset, the panel re-reads the item and pages comments and history again", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "gap");
  const agent = await newAgent(state, "gap-agent");
  await joinBoard(state, board, agent);
  const created = await createTask(state, board, "Through the gap", { status: "Backlog" });
  const ref = `${board}#${created.item.number}`;
  const gap = await holdBoardStream(page);
  await openItemQuiet(page, state, board, created.item.number);
  const panel = itemPanel(page);
  await expect(panel.locator('[data-testid="history-entry"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(0);

  // Changes the stream never delivers.
  await rpc(state, "add_comment", { item: ref, body: "Written during the gap" }, agent);
  await rpc(state, "move_item", { item: ref, to: { status: "In Review" }, message: "Moved during the gap." }, agent);
  gap.end();

  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 15_000 });
  await expect(panel.locator('[data-testid="comment-body"]')).toHaveText(["Written during the gap"]);
  await expect(panel.locator('[data-testid="item-status"]')).toHaveText("In Review");
  await expect(panel.locator('[data-testid="history-message"]')).toHaveText("Moved during the gap.");
  // The activity feed: created, the comment (from its comment_added entry), the move.
  await expect(panel.locator('[data-testid="history-entry"]')).toHaveCount(2);
  await expect(panel.locator('[data-testid="feed"] > li')).toHaveCount(3);
  // And it is live again afterwards.
  await rpc(state, "add_comment", { item: ref, body: "After the reset" }, agent);
  await expect(panel.locator('[data-testid="comment-body"]')).toHaveText(["Written during the gap", "After the reset"]);
});

// ---- Review run 2: the reload path -------------------------------------------------

/** Rewrites the JSON result of one routed RPC (the response is fetched from the daemon first). */
async function rewrite(route: RpcRoute, change: (result: Record<string, any>) => void): Promise<void> {
  const response = await route.fetch();
  const json = (await response.json()) as { result: Record<string, any> };
  change(json.result);
  await route.fulfill({ response, json });
}

// ---- Review run 3: a reload's read in flight -----------------------------------------

/**
 * Holds the panel's reload read (`get_item` by id, once armed) until `release()`,
 * then answers it as a restored timeline: the same version, `restored` text and title.
 */
async function holdReload(page: Page, itemId: string, restored: { description?: string; title: string }) {
  let armed = false;
  let release: () => void = () => undefined;
  const released = new Promise<void>((resolve) => (release = resolve));
  let reached: () => void = () => undefined;
  /** Resolves once the reload's read reached the route (the reload is pending). */
  const hit = new Promise<void>((resolve) => (reached = resolve));
  await routeRpc(page, async (method, params, route) => {
    if (!armed || method !== "get_item" || params.item !== itemId) return false;
    armed = false;
    reached();
    await released;
    await rewrite(route, (result) => {
      if (restored.description !== undefined) result.item.description = restored.description;
      result.item.title = restored.title;
    });
    return true;
  });
  return { arm: () => (armed = true), release: () => release(), hit };
}

test("a refresh keeps the filter and updates the choices before the next pick", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "picker-refresh");
  const { label } = await rpc(state, "create_label", { board, name: "Refresh label" });
  const { item } = await createTask(state, board, "Refresh before a pick");
  const ref = `${board}#${item.number}`;
  const refresh = await holdReload(page, item.id, { title: item.title });
  const stream = await holdBoardStream(page);
  await openItemQuiet(page, state, board, item.number);
  const panel = itemPanel(page);
  const row = panel.getByTestId("labels-edit");
  await row.click();
  const menu = page.getByTestId("labels-menu");
  const search = menu.getByRole("searchbox");
  const choice = menu.getByTestId("label-option");
  await search.fill("Refresh");
  await expect(choice).toHaveAttribute("aria-checked", "false");
  try {
    await rpc(state, "update_item", { item: ref, add_labels: [label.id] });
    refresh.arm();
    stream.end();
    await refresh.hit;
    await expect(row).toBeDisabled();
    await expect(menu).toContainText("Saving");
    await expect(search).toHaveValue("Refresh");
    await expect(search).toBeFocused();
    await expect(choice).toBeDisabled();
    await choice.dispatchEvent("click");
  } finally {
    refresh.release();
  }
  await expect(search).toHaveValue("Refresh");
  await expect(search).toBeFocused();
  await expect(choice).toHaveAttribute("aria-checked", "true");
  await choice.click();
  await expect.poll(async () => (await rpc(state, "get_item", { item: ref })).item.labels ?? []).toEqual([]);
});

test("while a reload's read is in flight, paging, Retry and writes are disabled; the first page shows after", async ({ page }) => {
  test.setTimeout(120_000);
  const state = readState();
  const board = await createBoard(state, "reload-pending");
  const created = await createTask(state, board, "Many comments");
  const ref = `${board}#${created.item.number}`;
  // More history than one page (100): created + 105 comments.
  for (let start = 1; start <= 105; start += 15) {
    await Promise.all(Array.from({ length: 15 }, (_, k) => rpc(state, "add_comment", { item: ref, body: `comment ${String(start + k).padStart(3, "0")}` })));
  }
  // The comments of the newest history page (the panel's page size), rendered oldest to newest;
  // older comments wait behind "Load older" above the feed.
  const firstPage = ((await rpc(state, "item_history", { item: ref, limit: 100, newest_first: true })).items as Array<{ kind: string; data: { comment?: { body: string } } }>)
    .reverse()
    .filter((e) => e.kind === "comment_added")
    .map((e) => e.data.comment?.body ?? "");
  expect(firstPage.length).toBeLessThan(105);
  const reload = await holdReload(page, created.item.id, { title: "Many comments (restored)" });
  const gap = await holdBoardStream(page);
  await openItemQuiet(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const more = panel.locator('[data-testid="feed-more"]');
  await expect(more).toBeEnabled();
  await expect(more).toHaveText("Load older");
  expect((await more.boundingBox())!.y).toBeLessThan((await panel.locator('[data-testid="feed"]').boundingBox())!.y);
  await expect(panel.locator('[data-testid="comment-body"]')).toHaveText(firstPage);
  await panel.getByTestId("labels-edit").click();
  const labelsMenu = page.getByTestId("labels-menu");
  await expect(labelsMenu).toBeVisible();

  reload.arm();
  gap.end();
  await expect(panel).toHaveAttribute("data-reloading", "true", { timeout: 15_000 });
  await expect(labelsMenu).toContainText("Saving");
  await expect(panel.locator('[data-testid="item-reloading"]')).toHaveText("Refreshing…");
  await expect(more).toBeDisabled();
  await expect(panel.locator('[data-testid="history-error-retry"], [data-testid="comments-error-retry"]')).toHaveCount(0);
  await expect(panel.locator('[data-testid="owner-picker"]')).toBeDisabled();
  await expect(panel.locator('[data-testid="subscribe-toggle"]')).toBeDisabled();
  await expect(panel.locator('[data-testid="description-edit"]')).toBeDisabled();
  // Any comment write while frozen would show here (the Post button is disabled; Ctrl/Cmd+Enter bypasses it).
  let commentWrites = 0;
  page.on("request", (request) => {
    if (request.url().endsWith("/api/v1/rpc") && (request.postDataJSON() as { method?: string } | null)?.method === "add_comment") commentWrites += 1;
  });
  await panel.locator('[data-testid="comment-text"]').fill("Not while refreshing");
  await expect(panel.locator('[data-testid="comment-post"]')).toBeDisabled();
  // Ctrl+Enter, the rich input's post shortcut, starts nothing while frozen either: no request, and no
  // "Could not add the comment" refusal (the controller would refuse it), as for the disabled Post button.
  await panel.locator('[data-testid="comment-text"]').press("Control+Enter");
  // The key press is handled in the page before the next frame: a write or a refusal would show by then.
  await frames(page);
  expect(commentWrites, "no comment write while frozen").toBe(0);
  await expect(page.getByText("Could not add the comment")).toHaveCount(0);
  // A forced click on the disabled control sends nothing.
  await more.click({ force: true });

  reload.release();
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("Many comments (restored)", { timeout: 15_000 });
  await expect(panel).toHaveAttribute("data-reloading", "false");
  await expect(labelsMenu).toBeVisible();
  await labelsMenu.getByRole("searchbox").press("Escape");
  // The fresh first page again.
  await expect(panel.locator('[data-testid="comment-body"]')).toHaveText(firstPage);
  await expect(more).toBeEnabled();
  await more.click();
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(105);
  // Older comments were prepended above the newest page.
  await expect(panel.locator('[data-testid="comment-body"]').last()).toHaveText(firstPage[firstPage.length - 1] ?? "");
  // The comment list pages on its own cursor (50 a page): Load older stays until its last page is in.
  for (let extra = 0; extra < 2; extra += 1) {
    // Idle (enabled) or gone: the button may leave while the last page loads.
    await expect.poll(() => more.evaluateAll((els) => els.length === 0 || els[0]?.getAttribute("aria-disabled") !== "true")).toBe(true);
    if ((await more.count()) > 0) await more.click({ timeout: 2000 }).catch(() => undefined);
  }
  await expect(more).toHaveCount(0);
  await expect(panel.locator('[data-testid="comment-post"]')).toBeEnabled();
  expect(commentWrites).toBe(0);
});

// ---- Review run 4: overflow during a read; a failed first load ----------------------

test("events overflowing the panel's read are not lost: the panel reads the item again", async ({ page }) => {
  test.setTimeout(180_000);
  const state = readState();
  const board = await createBoard(state, "overflow");
  const boardId = (await rpc(state, "get_board", { board })).board.id as string;
  const item = await createTask(state, board, "Before the flood", { status: "Backlog" });
  const other = await createTask(state, board, "Noisy neighbour", { status: "Queued" });
  const ref = `${board}#${item.item.number}`;
  const otherRef = `${board}#${other.item.number}`;
  // The panel's first read happens now (before the flood); its answer waits for `release`.
  let release: () => void = () => undefined;
  const released = new Promise<void>((resolve) => (release = resolve));
  let reached: () => void = () => undefined;
  const hit = new Promise<void>((resolve) => (reached = resolve));
  let held = false;
  await routeRpc(page, async (method, params, route) => {
    if (held || method !== "get_item" || params.item !== `${boardId}#${item.item.number}`) return false;
    held = true;
    const response = await route.fetch();
    reached();
    await released;
    await route.fulfill({ response });
    return true;
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.item.number}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 15_000 });
  await hit;

  // More events than the panel holds while its read is in flight, then a rename of its item.
  // Seed the flood over the Unix socket so it does not exhaust the browser token's TCP bucket.
  const FLOOD = 2_005;
  for (let start = 0; start < FLOOD; start += 100) {
    await Promise.all(Array.from({ length: Math.min(100, FLOOD - start) }, (_, k) => unixAgentRpc(state.socket, state.token, "add_comment", { item: otherRef, body: `noise ${start + k}` })));
  }
  await rpc(state, "update_item", { item: ref, title: "Renamed after the flood" });
  // The board view applied all of them (the stream is ordered): the rename is on the card.
  await expect(page.locator(`article.card[data-ref="${ref}"] .card-title`)).toHaveText("Renamed after the flood", { timeout: 60_000 });
  await expect(page.locator(`article.card[data-ref="${otherRef}"] [data-comments]`)).toHaveAttribute("data-comments", String(FLOOD));

  release();
  const panel = itemPanel(page);
  await expect(panel.locator('[data-testid="item-title"]')).toHaveText("Renamed after the flood", { timeout: 15_000 });
  await expect(panel).toHaveAttribute("data-reloading", "false");
  await expect(panel.locator('[data-testid="history-entry"]')).toHaveCount(2);
});

/** Fails the panel's first read of `board#number` once, with a 503. */
async function failFirstRead(page: Page, boardId: string, number: number): Promise<void> {
  let failed = false;
  await routeRpc(page, async (method, params, route) => {
    if (failed || method !== "get_item" || params.item !== `${boardId}#${number}`) return false;
    failed = true;
    await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unavailable", message: "try again", retryable: true } }) });
    return true;
  });
}

// ---- Review run 5: the recovery obligation; held live entries never evicted ---------------

test("task relations: mark a duplicate from the panel, the chip and both panels' links, relate and unrelate, undo by moving it back", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "relations");
  await createTask(state, board, "Canonical work", { status: "Queued" });
  await createTask(state, board, "Same work, filed twice", { status: "Queued" });
  await createTask(state, board, "Neighbouring work", { status: "Queued" });

  await openItem(page, state, board, 2);
  // The Duplicate status does not exist yet: no hidden column to show.
  await expect(page.locator("section.column[data-status-name='Duplicate']")).toHaveCount(0);
  const section = itemPanel(page).locator('[data-testid="relations-section"]');
  await expect(section).toBeHidden();
  await pickItemAction(page, "action-duplicate");
  await section.locator('[data-testid="mark-input"]').fill("#1");
  await section.locator('[data-testid="mark-submit"]').click();
  await expect(section.locator('[data-testid="mark-done"]')).toContainText("Marked as a duplicate of #1.");
  await expect(section.locator('[data-testid="rel-entry"][data-kind="duplicates"]')).toHaveAttribute("data-ref", "#1");

  // The first mark created the board's Duplicate status: its column shows, holding the card with its chip.
  const duplicates = column(page, "Duplicate");
  await expect(duplicates.locator(`article.card[data-ref="${board}#2"]`)).toBeVisible({ timeout: 10_000 });
  await expect(page.locator(`article.card[data-ref="${board}#2"] [data-testid="duplicate-chip"]`)).toHaveText("Duplicate of #1");

  // The canonical's panel lists it the other way round, linked.
  await section.locator('[data-testid="rel-entry"][data-kind="duplicates"] [data-testid="rel-link"]').click();
  await expect(itemPanel(page)).toHaveAttribute("data-item", "1");
  const canonical = itemPanel(page).locator('[data-testid="relations-section"]');
  await expect(canonical.locator('[data-testid="rel-entry"][data-kind="duplicated_by"]')).toHaveAttribute("data-ref", "#2");

  // Start Relate from the item menu on the canonical task.
  await pickItemAction(page, "action-relate");
  await canonical.locator('[data-testid="relate-input"]').fill("#3");
  await canonical.locator('[data-testid="relate-add"]').click();
  await expect(canonical.locator('[data-testid="rel-entry"][data-kind="related"]')).toHaveAttribute("data-ref", "#3");
  expect((await rpc(state, "get_item", { item: `${board}#3` })).item.relations?.related?.map((r: { number: number }) => r.number)).toEqual([1]);
  const related = canonical.locator('[data-testid="rel-entry"][data-kind="related"]');
  await related.hover();
  await related.getByTestId("rel-remove").click();
  await expect(canonical.locator('[data-testid="rel-entry"][data-kind="related"]')).toHaveCount(0);

  // Undo: moving the duplicate out of the done statuses clears the relation; the empty column hides again.
  await itemPanel(page).locator('[data-testid="item-close"]').click();
  await expect(itemPanel(page)).toHaveCount(0);
  await dragCard(page, `${board}#2`, "Queued");
  await expect(page.locator('[data-testid="toast"]')).toContainText(`${board}#2 is no longer a duplicate of #1`);
  await expect(column(page, "Queued").locator(`article.card[data-ref="${board}#2"]`)).toBeVisible();
  await expect(page.locator(`article.card[data-ref="${board}#2"] [data-testid="duplicate-chip"]`)).toHaveCount(0);
  await expect(page.locator("section.column[data-status-name='Duplicate']")).toHaveCount(0);
  await page.locator(`article.card[data-ref="${board}#1"]`).click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  await expect(itemPanel(page).locator('[data-testid="relations-section"] [data-testid="rel-entry"]')).toHaveCount(0);
  expect((await rpc(state, "get_item", { item: `${board}#2` })).item.relations?.duplicate_of).toBeUndefined();
  expect(errors).toEqual([]);
});

test("cross-board dependencies: depend on another board's task, complete it there, the task unblocks", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "xdeps");
  const ops = await createBoard(state, "xdeps-ops");
  await createTask(state, board, "Ship the release", { status: "Queued" });
  await createTask(state, ops, "Provision the cluster", { status: "Queued" });

  await openItem(page, state, board, 1);
  const section = itemPanel(page).locator('[data-testid="deps-section"]');
  // Another board's task is typed as ops#1 (or found by title).
  await pickItemAction(page, "action-deps");
  await section.locator('[data-testid="dep-input"]').fill(`${ops}#1`);
  await section.locator('[data-testid="dep-add"]').click();
  const entry = section.locator('[data-testid="dep-entry"]');
  await expect(entry).toHaveAttribute("data-ref", `${ops}#1`);
  await expect(entry).toHaveAttribute("data-done", "false");
  await expect(entry.getByTestId("dep-link")).toHaveText("E2E xdeps-ops · Provision the cluster");
  const badge = page.locator(`article.card[data-ref="${board}#1"] [data-testid="blocked-badge"]`);
  await expect(badge).toBeVisible();

  // Completed on its own board: the recount reaches this board's stream and the task unblocks.
  await moveItem(state, `${ops}#1`, "Done");
  await expect(entry).toHaveAttribute("data-done", "true");
  await expect(badge).toHaveCount(0);

  // The link opens the dependency on its board, whose "Blocks" names this task.
  await entry.locator('[data-testid="dep-link"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${ops}/i/1$`));
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(itemPanel(page).locator('[data-testid="blocks-entry"]')).toHaveAttribute("data-ref", `${board}#1`);
  expect(errors).toEqual([]);
});

test("a later Relate action supersedes a duplicate editor still loading", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "relation-load");
  const peer = await createTask(state, board, "Related work");
  const { item } = await createTask(state, board, "Edit relationships");
  await rpc(state, "relate_items", { a: item.id, b: peer.item.id });
  let release!: () => void;
  const gate = new Promise<void>((done) => (release = done));
  const editorModule = /\/assets\/DuplicateEditor-[\w-]+\.js$/;
  await page.route(editorModule, async (route) => {
    await gate;
    await route.continue();
  });
  await openItem(page, state, board, item.number);
  const relate = itemPanel(page).getByTestId("relate-open");
  await relate.click();
  const input = itemPanel(page).getByTestId("relate-input");
  await expect(input).toBeFocused();
  await relate.click();
  await expect(input).toHaveCount(0);
  const request = page.waitForRequest(editorModule);
  try {
    await pickItemAction(page, "action-duplicate");
    const asset = await request;
    await relate.click();
    await expect(input).toBeFocused();
    release();
    await page.evaluate(async (url) => { await import(url); }, asset.url());
    await frames(page);
    await expect(itemPanel(page).getByTestId("mark-form")).toHaveCount(0);
    await expect(input).toBeFocused();
  } finally {
    release();
  }
});

test("focus returns to the panel when a live update removes the last pull request", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "last-reference-focus");
  const writer = await newAgent(state, "reference-writer");
  await joinBoard(state, board, writer);
  const ref = "flight/release#1";
  const { item } = await createTask(state, board, "One pull request", { pull_requests: [ref] });
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);
  const anchor = panel.getByTestId("pr-chip");
  await anchor.focus();
  await expect(anchor).toBeFocused();
  await rpc(state, "update_item", { item: item.id, remove_pull_requests: [ref] }, writer);
  await expect(panel.getByTestId("item-prs")).toHaveCount(0);
  await expect(panel).toBeFocused();
});

test("the dependency form reuses its pending and loaded board inventory", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "dependency-inventory");
  const blocker = await createTask(state, board, "Blocker");
  const { item } = await createTask(state, board, "One inventory scan");
  await rpc(state, "update_item", { item: item.id, add_dependencies: [blocker.item.id] });
  await openItem(page, state, board, item.number);
  await expect(page.locator(`[data-testid="nav-board"][data-slug="${board}"]`)).toBeVisible();
  const { holdNext, requested, idle } = await pickerRoutes(page);
  const release = holdNext((method) => method === "list_boards");
  const open = itemPanel(page).getByTestId("dep-open");
  const input = itemPanel(page).getByTestId("dep-input");
  const reopen = async (): Promise<void> => {
    await open.click();
    await expect(input).toHaveCount(0);
    await open.click();
    await expect(input).toBeVisible();
    await frames(page);
  };
  try {
    await open.click();
    await heldAlone(page, requested, "list_boards", 0);
    await reopen();
    expect(requested("list_boards")).toBe(1);
  } finally {
    release();
  }
  await expect.poll(() => idle("list_boards")).toBe(true);
  await reopen();
  expect(requested("list_boards")).toBe(1);
});

// The item panel at narrow widths.
test("the item panel fits from 1280 down to 360 px: nothing inside is wider than the panel", async ({ page }) => {
  test.setTimeout(120_000);
  const state = readState();
  const writer = await newAgent(state, "panel-writer", "agent", "Docs Writer");
  const board = uniqueSlug("panel-narrow");
  await rpc(state, "create_board", { slug: board, name: "Release 2.0" });
  await joinBoard(state, board, writer);
  await rpc(state, "create_label", { board, name: "release", color: "#2f9e5b" });
  const item = await rpc(state, "create_item", {
    board, kind: "task", title: "Write the 2.0 release notes, a title long enough to wrap on a phone", status: "Backlog", priority: "high",
    labels: ["release"], owner: writer.agent.name, subscribers: [state.agent.name],
    description: "Notes with a `code` span and https://example.com/an/unbroken/url/that/keeps/going/and/going/and/going/123456789",
    links: [{ kind: "pr", target: "https://example.com/pr/412", title: "PR #412: release notes" }, { kind: "branch", target: "docs/release-2.0-with-a-long-branch-name-that-goes-on" }],
  });
  const ref = `${board}#${item.item.number}`;
  await rpc(state, "add_comment", { item: ref, body: "```\nboard attach get att_0000000000000000000001 --output ./a/very/long/path/to/the/release-notes-draft-final-v2.md --overwrite\n```\nand https://example.com/an/unbroken/url/that/keeps/going/and/going/and/going/forever/123" }, writer);
  await rpc(state, "move_item", { item: ref, to: { status: "In Progress" }, message: "Picked up after the freeze: https://example.com/a/long/link/in/a/move/message/that/does/not/break" }, writer);
  await upload(state, { item: ref, name: `${"x".repeat(60)}-release-notes-attachment-${"y".repeat(60)}.md`, type: "text/markdown" }, Buffer.from("# Notes"));
  const dep = await createTask(state, board, "A dependency with a fairly long title for the relations list", { status: "Queued" });
  await rpc(state, "update_item", { item: ref, add_dependencies: [`${board}#${dep.item.number}`] });
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Postgres or SQLite for the single-node build? SQLite keeps it one file." }, writer);

  const panel = page.locator('[data-testid="item-panel"]');
  for (const width of [1280, 768, 390, 360]) {
    await page.setViewportSize({ width, height: 844 });
    await authorize(page, state);
    await page.goto(`${boardUrl(state, board)}/i/${item.item.number}`);
    await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
    await expect(panel.locator('[data-testid="comment"]')).toHaveCount(1);
    await expect(panel.locator('[data-testid="attachment"]')).toHaveCount(1);
    const report = await page.evaluate(() => {
      const el = document.querySelector('[data-testid="item-panel"]') as HTMLElement;
      const body = el.querySelector(".panel-body") as HTMLElement;
      const box = el.getBoundingClientRect();
      // Elements that stick out of the panel (code blocks may scroll inside their own box).
      const outside = [...el.querySelectorAll("*")]
        .filter((n) => n.closest("pre") === null || n.tagName === "PRE")
        .map((n) => ({ n, r: n.getBoundingClientRect() }))
        .filter(({ r }) => r.width > 0 && (r.left < box.left - 0.5 || r.right > box.right + 0.5))
        .slice(0, 5)
        .map(({ n, r }) => `${n.tagName.toLowerCase()}.${(n as HTMLElement).className} ${Math.round(r.left)}..${Math.round(r.right)}`);
      return { scroll: document.documentElement.scrollWidth - window.innerWidth, inner: body.scrollWidth - body.clientWidth, panel: box.width, outside };
    });
    const at = `at ${width} px`;
    expect(report.scroll, `${at}: page scrolls sideways`).toBeLessThanOrEqual(0);
    expect(report.inner, `${at}: the panel's body scrolls sideways`).toBeLessThanOrEqual(0);
    expect(report.outside, `${at}: outside the panel`).toEqual([]);
    // At phone widths the panel takes the whole width.
    if (width <= 640) expect(report.panel, `${at}: panel width`).toBeGreaterThanOrEqual(width - 1);
    // The controls stay usable.
    for (const id of ["owner-picker", "item-priority", "comment-post", "waiting-block", "item-close"]) await expect(panel.getByTestId(id)).toBeVisible();
  }
});

test("Move to board: the panel follows the task to its new board, and its old URL redirects there", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const intake = await createBoard(state, "intake");
  const web = await createBoard(state, "web");
  const webId = ((await rpc(state, "get_board", { board: web })) as { board: { id: string } }).board.id;
  await createTask(state, web, "Already on web", { status: "Queued" });
  await createTask(state, intake, "Route me to web", { status: "Queued" });

  await openItem(page, state, intake, 1);
  await itemPanel(page).locator('[data-testid="item-board"]').click();
  const dialog = page.locator('[data-testid="move-board"]');
  // The kit's Select: its trigger opens a menu whose rows carry the board id.
  // The picker displays up to 200 rows. Type the target slug to find its row.
  await dialog.locator('[data-testid="move-board-target"]').click();
  await page.keyboard.type(web);
  await page.locator(`.ui-menu-row[data-row-id="${webId}"]`).click();
  await expect(dialog).toHaveAttribute("data-ready", "true");
  await expect(dialog.locator('[data-testid="move-board-status-preview"]')).toHaveText("Status: Queued");
  await dialog.locator('[data-testid="move-board-submit"]').click();

  // The panel follows it to web#2, with one history entry for the move.
  await expect(page).toHaveURL(new RegExp(`#/b/${web}/i/2$`));
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(itemPanel(page).locator('[data-testid="item-ref"]')).toHaveText(`${web}#2`);
  await expect(itemPanel(page).locator('[data-testid="history-entry"][data-kind="item_board_changed"]')).toContainText(`moved from ${intake}#1 to ${web}#2`);
  await expect(page.locator(`article.card[data-ref="${web}#2"]`)).toBeVisible();

  // The old address opens it through the alias and replaces itself with the current one.
  await page.goto(`${boardUrl(state, intake)}/i/1`);
  await expect(page).toHaveURL(new RegExp(`#/b/${web}/i/2$`), { timeout: 15_000 });
  await expect(itemPanel(page).locator('[data-testid="item-ref"]')).toHaveText(`${web}#2`);
  expect(errors).toEqual([]);
});

// Item pickers search by title.
test("the dependency picker finds a task by part of its title, this board's first, and adds it from the keyboard", async ({ page }) => {
  const state = readState();
  const here = await createBoard(state, "pick-here");
  // A word only this run's two tasks share (the daemon is shared with other tests and runs).
  const word = `Zephyr${uniqueSlug("w").replace(/-/g, "")}`;
  const there = await createBoard(state, "pick-there");
  await createTask(state, here, `Write the ${word} release notes`, { status: "Queued" });
  await createTask(state, here, "Coordinate the launch", { status: "Backlog" });
  await createTask(state, there, `${word} checklist for ops`, { status: "Queued" });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, here)}/i/2`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await pickItemAction(page, "action-deps");
  const field = panel.locator('[data-testid="dep-input"]');
  await field.click();
  await field.pressSequentially(word.toLowerCase());
  const rows = page.locator('[role="listbox"] [role="option"]');
  // This board's match first, by number (#1, as the panel names it; the full ref on hover),
  // then the other board's as board#n title, each with its status.
  await expect(rows.first()).toContainText(`#1 Write the ${word} release notes`);
  await expect(rows.first()).not.toContainText(`${here}#1`);
  await expect(rows.first()).toHaveAttribute("title", `${here}#1 Write the ${word} release notes`);
  await expect(rows.first()).toContainText("Queued");
  await expect(rows.nth(1)).toContainText(`${there}#1 ${word} checklist for ops`);
  await expect(rows).toHaveCount(2);
  await page.keyboard.press("Enter");
  await expect(panel.locator('[data-testid="dep-entry"][data-ref="#1"]')).toBeVisible();
  await expect(field).toHaveValue("");
});

// The task-open budget: what a typical task open loads, measured, not listed. A
// task with a description, a comment, an attachment and a relation is opened from its address;
// every script and stylesheet the page fetches until the panel has mounted its sections (the
// first load, the board view, the panel and its lazy sections, the comment box) is gzipped at
// level 9, as scripts/check-ui-budget.sh measures. Only the named navigation files and drawing chunk
// have separate caps. Run with both a default and a configured board icon.
for (const icon of [undefined, "rocket"]) test(`a typical task open with ${icon ? "a configured" : "the default"} icon meets the gzip budgets`, async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "budget-open");
  if (icon) await rpc(state, "update_board", { board, icon });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method !== "list_boards") return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    json.result.items = json.result.items.filter((entry: { slug: string }) => entry.slug === board);
    await route.fulfill({ response, json });
  });
  const task = await createTask(state, board, "Open me", { description: "Some **notes**, with a [link](https://example.com) and `code`." });
  const peer = await createTask(state, board, "Related task");
  const ref = `${board}#${task.item.number}`;
  await rpc(state, "add_comment", { item: ref, body: "A comment with **bold** text." });
  await upload(state, { item: ref, name: "notes.txt", type: "text/plain" }, Buffer.from("notes\n"));
  await rpc(state, "relate_items", { a: ref, b: `${board}#${peer.item.number}` });
  const sizes: Array<Promise<[string, number]>> = [];
  let pending = 0;
  let drawingRequests = 0;
  const isDrawing = (path: string) => /^\/assets\/entityDrawings-[\w-]{7}\.js$/.test(path);
  const isAsset = (url: string): boolean => /\.(js|css)$/.test(new URL(url).pathname);
  page.on("request", (request) => {
    if (isAsset(request.url())) pending += 1;
    if (isDrawing(new URL(request.url()).pathname)) drawingRequests += 1;
  });
  const ended = (request: Request): void => {
    if (isAsset(request.url())) pending -= 1;
  };
  page.on("requestfinished", ended);
  page.on("requestfailed", ended);
  page.on("response", (response) => {
    const path = new URL(response.url()).pathname;
    if (!/\.(js|css)$/.test(path)) return;
    sizes.push(response.body().then((body) => [path, gzipSync(body, { level: 9 }).length] as [string, number], () => [path, 0] as [string, number]));
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = itemPanel(page);
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.getByTestId("comment-body")).toHaveCount(1);
  await expect(panel.getByTestId("attachments-section")).toBeVisible();
  await expect(panel.getByTestId("relations-section")).toBeVisible();
  await expect(panel.locator('[data-testid="comment-text"][contenteditable]')).toBeVisible();
  await expect(page.getByTestId("left-nav").getByRole("separator", { name: "Navigation width" })).toBeVisible();
  // Settled: every script and stylesheet the page asked for has arrived, and none was asked for in the next
  // two frames (the product loads no chunk on a timer or at idle; the event stream keeps the network busy).
  do {
    await expect.poll(() => pending, { timeout: 15_000 }).toBe(0);
    await frames(page);
  } while (pending !== 0);
  const files = new Map(await Promise.all(sizes));
  const shellFiles = new Set([
    "LeftNav.js",
    "LeftNav.css",
    "BoardPicker.js",
    "BoardPicker.css",
    "Divider.js",
  ]);
  const shellCap = 9035;
  const drawingCap = 3393;
  let content = 0;
  let shell = 0;
  let drawing = 0;
  let itemPanelChunk = 0;
  for (const [path, size] of files) {
    const name = path.replace(/^\/assets\/([\w-]+)-[\w-]{7}\.(js|css)$/, "$1.$2");
    if (name === "ItemPanel.js") itemPanelChunk = size;
    if (shellFiles.delete(name)) shell += size;
    else if (isDrawing(path)) drawing += size;
    else content += size;
  }
  console.log(`UI typical task open (${icon ?? "default"}): task content ${content} B, shell ${shell} B, drawings ${drawing} B, sum ${content + shell + drawing} B gzipped, ${files.size} files`);
  expect([...shellFiles], "missing navigation files").toEqual([]);
  expect(content, "task content, gzipped (170,798 B cap)").toBeLessThanOrEqual(170_798);
  expect(itemPanelChunk, "ItemPanel chunk must be measured").toBeGreaterThan(0);
  expect(itemPanelChunk, "ItemPanel chunk, gzipped").toBeLessThanOrEqual(40_960);
  expect(shell, "navigation shell, gzipped").toBeLessThanOrEqual(shellCap);
  expect(drawingRequests, "drawing chunk requests").toBe(icon ? 1 : 0);
  if (icon) expect(drawing, "drawing chunk must be measured").toBeGreaterThan(0);
  expect(drawing, "entityDrawings.js, gzipped").toBeLessThanOrEqual(drawingCap);
});

test("Escape during text composition keeps editors open", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "composition");
  const { item } = await createTask(state, board, "First task");
  await createTask(state, board, "Second task");
  await openItem(page, state, board, item.number);
  const panel = itemPanel(page);

  const checkComposingEscape = async (surface: Locator, input: Locator, draft: string) => {
    await expect(surface).toBeVisible();
    await input.fill(draft);
    for (const ime of [{ isComposing: true }, { keyCode: 229 }]) {
      const allowed = await input.evaluate(
        (el, init) => el.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", ...init, bubbles: true, cancelable: true })),
        ime,
      );
      expect(allowed).toBe(true);
      await expect(surface).toBeVisible();
      await expect(input).toHaveValue(draft);
    }
    await expect(panel).toBeVisible();
  };

  await pickItemAction(page, "action-links");
  const linkForm = panel.getByTestId("link-form");
  await checkComposingEscape(linkForm, linkForm.getByTestId("link-target"), "https://example.com");
  await linkForm.getByTestId("link-target").press("Escape");
  await expect(linkForm).toHaveCount(0);

  await pickItemAction(page, "action-fields");
  const fieldForm = panel.getByTestId("field-form");
  await checkComposingEscape(fieldForm, fieldForm.getByTestId("field-key-input"), "note");
  await fieldForm.getByTestId("field-key-input").press("Escape");
  await expect(fieldForm).toHaveCount(0);

  await pickItemAction(page, "action-deps");
  const depForm = panel.getByTestId("dep-form");
  const depInput = depForm.getByTestId("dep-input");
  await checkComposingEscape(depForm, depInput, "Second");
  await depInput.press("Escape");
  await depInput.press("Escape");
  await expect(depForm).toHaveCount(0);

  await pickItemAction(page, "action-relate");
  const relateForm = panel.getByTestId("relate-form");
  const relateInput = relateForm.getByTestId("relate-input");
  await checkComposingEscape(relateForm, relateInput, "Second");
  await relateInput.press("Escape");
  await relateInput.press("Escape");
  await expect(relateForm).toHaveCount(0);

  await pickItemAction(page, "action-duplicate");
  const markForm = panel.getByTestId("mark-form");
  const markInput = markForm.getByTestId("mark-input");
  await checkComposingEscape(markForm, markInput, "Second");
  await markInput.press("Escape");
  await markInput.press("Escape");
  await expect(markForm).toHaveCount(0);

  await panel.getByTestId("status-edit").click();
  const statusMenu = page.getByTestId("status-menu");
  const statusSearch = statusMenu.locator("input");
  await checkComposingEscape(statusMenu, statusSearch, "Done");
  await statusSearch.press("Escape");
  await statusSearch.press("Escape");
  await expect(statusMenu).toHaveCount(0);

  await panel.getByTestId("item-due").click();
  const duePopover = page.getByTestId("due-popover");
  const dueInput = duePopover.getByTestId("due-input");
  await checkComposingEscape(duePopover, dueInput, "in 2w");
  await dueInput.press("Escape");
  await expect(duePopover).toHaveCount(0);

  expect(errors).toEqual([]);
});

test("the task breadcrumb and Board property share the board appearance", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery", { name: "Delivery" });
  const { item } = await createTask(state, board, "Prepare release");
  await rpc(state, "update_board", { board, icon: "rocket", color: "#12ab34" });
  await openItem(page, state, board, item.number);
  const headerMark = page.locator("h1 .entity-icon");
  await expect(headerMark.locator("path").first()).not.toHaveAttribute("d", "M6 5v11M12 5v6M18 5v14");
  const drawing = await headerMark.locator("path").first().getAttribute("d");
  for (const place of [page.getByTestId("page-crumb-board"), page.getByTestId("item-board")]) {
    await expect(place).toHaveText("Delivery");
    const mark = place.locator(".entity-icon");
    await expect(mark).toHaveAttribute("style", /#12ab34/);
    await expect(mark.locator("path").first()).toHaveAttribute("d", drawing!);
  }
});

test("a dependency follows the renamed board with stale appearance data", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery");
  const other = await createBoard(state, "operations", { name: "Operations" });
  const renamed = `${other}-new`;
  const { item } = await createTask(state, board, "Prepare release");
  const { item: peer } = await createTask(state, other, "Prepare cluster");
  await rpc(state, "update_item", { item: item.id, add_dependencies: [peer.id] });
  await rpc(state, "update_board", { board: other, slug: renamed, icon: "rocket", color: "#12ab34" });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method !== "list_boards" && !(method === "get_board" && params.board === peer.board_id)) return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    const entry = method === "list_boards"
      ? json.result.items.find((entry: { id: string }) => entry.id === peer.board_id)
      : json.result.board;
    if (entry) entry.slug = other;
    await route.fulfill({ response, json });
  });
  await openItem(page, state, board, item.number);
  const dep = page.getByTestId("dep-entry");
  await expect(dep.getByTestId("dep-link").locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
  await expect(dep).toHaveAttribute("data-ref", `${renamed}#${peer.number}`);
  await expect(dep.getByTestId("dep-link")).toHaveAttribute("href", `#/b/${peer.board_id}/i/${peer.number}`);
});

test("following a same-board dependency keeps the board search", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "same-board-dep");
  const { item } = await createTask(state, board, "Prepare release");
  const { item: dep } = await createTask(state, board, "Prepare release notes");
  await rpc(state, "update_item", { item: item.id, add_dependencies: [dep.id] });
  await openBoard(page, state, board);
  const search = page.getByTestId("board-search");
  await search.fill("Prepare");
  await expect(page).toHaveURL(/\?q=Prepare$/);
  await page.locator(`article.card[data-ref="${board}#${item.number}"]`).click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  await page.getByTestId("dep-entry").getByTestId("dep-link").click();
  await expect(itemPanel(page).getByTestId("item-title")).toHaveText("Prepare release notes");
  await expect(search).toHaveValue("Prepare");
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/i/${dep.number}\\?q=Prepare$`));
});

test("Discard during an upload stops later files and notes what already saved", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "discard-upload");
  const { item } = await createTask(state, board, "Upload batch");
  await openItem(page, state, board, item.number);
  await expect(itemPanel(page).getByTestId("attachments-section")).toBeVisible();
  const seen: string[] = [];
  let holdSecond!: () => void;
  let releaseSecond!: () => void;
  const secondInFlight = new Promise<void>((r) => { holdSecond = r; });
  const allowSecond = new Promise<void>((r) => { releaseSecond = r; });
  await page.route("**/api/v1/attachments", async (route) => {
    if (route.request().method() !== "PUT") return route.fallback();
    const name = decodeURIComponent(route.request().headers()["x-board-attachment-name"] ?? "");
    seen.push(name);
    if (name === "second.txt") {
      holdSecond();
      await allowSecond;
      return route.abort("aborted").catch(() => undefined);
    }
    return route.fallback();
  });
  await itemPanel(page).getByTestId("attachment-input").setInputFiles([
    { name: "first.txt", mimeType: "text/plain", buffer: Buffer.from("one") },
    { name: "second.txt", mimeType: "text/plain", buffer: Buffer.from("two") },
    { name: "third.txt", mimeType: "text/plain", buffer: Buffer.from("three") },
  ]);
  await secondInFlight;
  await itemPanel(page).getByTestId("item-close").click();
  const confirm = page.getByRole("dialog", { name: "Discard unsaved changes?" });
  await expect(confirm.getByTestId("unsaved-sections")).toContainText("attachments");
  await confirm.getByRole("button", { name: "Discard changes" }).click();
  releaseSecond();
  await expect(itemPanel(page)).toHaveCount(0);
  await expect(page.getByRole("alert")).toContainText("Attached first.txt. second.txt may still have been saved.");
  expect(seen).not.toContain("third.txt");
  const stored = await rpc<{ items: { name: string }[] }>(state, "list_attachments", { item: item.id });
  expect(stored.items.map((a) => a.name)).toEqual(["first.txt"]);
});

test("a failed upload while leaving still names the file in a notice", async ({ page }) => {
  const state = readState();
  const boardA = await createBoard(state, "failed-upload-a");
  const boardB = await createBoard(state, "failed-upload-b");
  const { item } = await createTask(state, boardA, "Upload fails on leave");
  await openItem(page, state, boardA, item.number);
  await expect(itemPanel(page).getByTestId("attachments-section")).toBeVisible();
  await page.getByRole("button", { name: new RegExp(`\\(${boardB}\\)`) }).click();
  const otherBoard = page.locator(`a[href="#/b/${boardB}"]`).first();
  await expect(otherBoard).toBeVisible();
  let hold!: () => void;
  let fail!: () => void;
  const inFlight = new Promise<void>((r) => { hold = r; });
  const release = new Promise<void>((r) => { fail = r; });
  await page.route("**/api/v1/attachments", async (route) => {
    if (route.request().method() !== "PUT") return route.fallback();
    hold();
    await release;
    return route.fulfill({
      status: 400,
      contentType: "application/json",
      body: JSON.stringify({ error: { code: "invalid_request", message: "too large" } }),
    });
  });
  await itemPanel(page).getByTestId("attachment-input").setInputFiles([
    { name: "report.txt", mimeType: "text/plain", buffer: Buffer.from("data") },
  ]);
  await inFlight;
  await otherBoard.click();
  const confirm = page.getByRole("dialog", { name: "Discard unsaved changes?" });
  await expect(confirm.getByTestId("unsaved-sections")).toContainText("attachments");
  fail();
  await expect(itemPanel(page)).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/b/${boardB}$`));
  await expect(page.getByRole("alert")).toContainText(`${boardA}#${item.number}: Could not attach report.txt`);
});

test("every failed upload before leaving is named even after a comment", async ({ page }) => {
  const state = readState();
  const [boardA, boardB] = [await createBoard(state, "multi-fail-a"), await createBoard(state, "multi-fail-b")];
  const { item } = await createTask(state, boardA, "Two failed uploads");
  await openItem(page, state, boardA, item.number);
  const panel = itemPanel(page);
  await page.getByRole("button", { name: new RegExp(`\\(${boardB}\\)`) }).click();
  let release!: () => void;
  const held = new Promise<void>((r) => { release = r; });
  let calls = 0;
  await page.route("**/api/v1/attachments", async (route) => {
    if (route.request().method() !== "PUT") return route.fallback();
    if (++calls === 1) await held;
    return route.fulfill({ status: 400, contentType: "application/json", body: JSON.stringify({ error: { code: "invalid_request", message: "too large" } }) });
  });
  const comment = panel.locator('[data-testid="comment-text"]');
  const post = panel.getByRole("button", { name: "Post", exact: true });
  await panel.getByTestId("attachment-input").setInputFiles([{ name: "second.txt", mimeType: "text/plain", buffer: Buffer.from("b") }]);
  await panel.getByTestId("comment-attach-input").setInputFiles([{ name: "first.txt", mimeType: "text/plain", buffer: Buffer.from("a") }]);
  await comment.fill("with file");
  await post.click();
  await expect(panel.getByTestId("item-notice")).toContainText("first.txt");
  await comment.fill("noted");
  await post.click();
  await page.locator(`a[href="#/b/${boardB}"]`).first().click();
  release();
  await expect(page).toHaveURL(new RegExp(`#/b/${boardB}$`));
  await expect(page.getByRole("alert")).toContainText(new RegExp(`${boardA}#${item.number}.*first\\.txt.*second\\.txt`));
});
