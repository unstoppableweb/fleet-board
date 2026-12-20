import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, createBoard, createTask, joinBoard, newAgent, openBoard, readState, rpc, type E2EState } from "../helpers";
import type { Credential } from "../rpc";

// Each test signs in as its own fresh human, so its inbox (and badge) holds
// only what the test sends it. Other agents act over RPC with their tokens.

const badge = (page: Page) => page.locator('[data-testid="inbox-toggle"]');
const panel = (page: Page) => page.locator('[data-testid="inbox-panel"]');
const items = (page: Page) => panel(page).locator('[data-testid="inbox-item"]');

async function unread(state: E2EState, as: Credential): Promise<number> {
  return ((await rpc(state, "inbox_counts", {}, as)) as { unread: number }).unread;
}

/** Waits until the page's private inbox stream is live and shows `count` unread. */
async function inboxReady(page: Page, count: number): Promise<void> {
  await expect(badge(page)).toHaveAttribute("data-stream", "live", { timeout: 10_000 });
  await expect(badge(page)).toHaveAttribute("data-unread", String(count));
}

async function openPanel(page: Page): Promise<void> {
  await badge(page).click();
  await expect(panel(page)).toBeVisible();
}

/** Marks the document so a reload (which would drop the mark) is detectable. */
async function markDocument(page: Page): Promise<void> {
  await page.evaluate(() => {
    (window as unknown as { __inboxMark?: number }).__inboxMark = 1;
  });
}

async function stillSameDocument(page: Page): Promise<void> {
  expect(await page.evaluate(() => (window as unknown as { __inboxMark?: number }).__inboxMark)).toBe(1);
}

/** A board with one task the reader subscribes to, and a commenter who joined it. */
async function subscribedTask(state: E2EState) {
  const reader = await newAgent(state, "inbox-reader", "human", "Rita Reader");
  const commenter = await newAgent(state, "inbox-commenter");
  const board = await createBoard(state, "inbox");
  await joinBoard(state, board, commenter);
  const created = await createTask(state, board, "Subscribed inbox task", { status: "Backlog", subscribers: [reader.agent.name] });
  const reference = `${board}#${created.item.number}`;
  // Comments reach only subscribers at `all` (the default level, `status`, hears status changes).
  await rpc(state, "set_subscription_level", { item: reference, agent: reader.agent.name, level: "all" });
  // Being added as a subscriber notified the reader (and auto-joined it): read
  // those first so each test starts from an empty unread count.
  await rpc(state, "mark_read", { all: true }, reader);
  expect(await unread(state, reader)).toBe(0);
  return { reader, commenter, board, reference };
}

test("a comment notification arrives live: badge and open panel, without a reload", async ({ page }) => {
  const state = readState();
  const { reader, commenter, board, reference } = await subscribedTask(state);
  await openBoard(page, state, board, reader);
  await inboxReady(page, 0);
  await expect(badge(page).locator('[data-testid="inbox-badge"]')).toHaveCount(0);
  await openPanel(page);
  await markDocument(page);
  const before = await items(page).count();

  await rpc(state, "add_comment", { item: reference, body: "Live comment for the subscriber." }, commenter);

  await expect(badge(page)).toHaveAttribute("data-unread", "1");
  await expect(badge(page).locator('[data-testid="inbox-badge"]')).toHaveText("1");
  await expect(items(page)).toHaveCount(before + 1);
  const comment = items(page).first();
  await expect(comment).toHaveAttribute("data-topic", "comment");
  await expect(comment).toHaveAttribute("data-unread", "true");
  await expect(comment.locator(".inbox-from")).toHaveText("system");
  await expect(comment.locator(".inbox-subject-ref")).toHaveText(reference.slice(reference.indexOf("#")));
  await expect(comment.locator(".inbox-subject")).toHaveAttribute("title", new RegExp(reference));
  await stillSameDocument(page);
});

test("opening a message reads it: body as text, ref link, badge decrements", async ({ page }) => {
  const state = readState();
  const { reader, commenter, board, reference } = await subscribedTask(state);
  await rpc(state, "add_comment", { item: reference, body: "Please review the API change." }, commenter);
  await rpc(state, "move_item", { item: reference, to: { status: "In Review" }, message: "Ready: see the PR." }, commenter);
  expect(await unread(state, reader)).toBe(2);

  await openBoard(page, state, board, reader);
  await inboxReady(page, 2);
  await openPanel(page);
  const status = items(page).and(page.locator('[data-topic="status"]'));
  await expect(status).toHaveAttribute("data-unread", "true");
  await status.click();

  const opened = panel(page).locator('[data-testid="inbox-message"]');
  await expect(opened.locator('[data-testid="message-body"]')).toContainText("Ready: see the PR.");
  await expect(opened.locator('[data-testid="inbox-ref"]')).toHaveText(`Open ${reference}`);
  await expect(badge(page)).toHaveAttribute("data-unread", "1");
  await expect.poll(() => unread(state, reader)).toBe(1);

  // Back on the list the status message is read; the comment is still unread.
  await opened.locator('[data-testid="inbox-back"]').click();
  await expect(items(page).and(page.locator('[data-topic="status"]'))).toHaveAttribute("data-unread", "false");
  await expect(items(page).and(page.locator('[data-topic="comment"]'))).toHaveAttribute("data-unread", "true");
  // Unread first.
  await expect(items(page).first()).toHaveAttribute("data-topic", "comment");
});

test("message bodies with HTML and script render as text", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "inbox-xss", "human");
  const sender = await newAgent(state, "inbox-sender");
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const board = await createBoard(state, "inbox-xss");
  await openBoard(page, state, board, reader);
  await inboxReady(page, 0);
  await openPanel(page);

  const body = '<img src=x onerror="window.__pwned=1"><script>window.__pwned=2</script><b>bold?</b>\nsecond line';
  const subject = '<i>subject</i><img src=y onerror="window.__pwned=3">';
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject, body }, sender);
  const row = items(page).first();
  await expect(row.locator(".inbox-subject")).toHaveText(subject);
  await row.click();

  const shown = panel(page).locator('[data-testid="message-body"]');
  await expect(shown).toHaveText(body);
  await expect(panel(page).locator(".inbox-message-subject")).toHaveText(subject);
  await expect(panel(page).locator("img, script, b, i")).toHaveCount(0);
  expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  expect(errors).toEqual([]);
});

test("a board_joined notification shows the instructions it references, as text", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "inbox-joined", "human");
  const instructions = "# Inbox board\n\nClaim before you edit.\n<b>stays text</b>";
  const board = await createBoard(state, "inbox-joined", { instructions });
  // Being made a subscriber auto-joins the reader: a board_joined (and a subscribe) notification.
  await createTask(state, board, "Auto-join task", { subscribers: [reader.agent.name] });
  await openBoard(page, state, board, reader);
  await expect(badge(page)).toHaveAttribute("data-stream", "live", { timeout: 10_000 });
  await openPanel(page);
  const joined = items(page).and(page.locator('[data-topic="board_joined"]'));
  await expect(joined).toHaveAttribute("data-unread", "true");
  await joined.click();
  const shown = panel(page).locator('[data-testid="message-instructions"]');
  await expect(shown).toHaveText(instructions);
  await expect(shown.locator("b")).toHaveCount(0);
  await expect(panel(page).locator('[data-testid="inbox-ref"]')).toHaveText(`Open ${board}`);
});
