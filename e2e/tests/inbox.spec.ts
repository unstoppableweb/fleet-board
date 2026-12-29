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
  await expect(panel(page).locator('[data-testid="inbox-empty"]', { hasText: /^Loading/ })).toHaveCount(0);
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

for (const scenario of ["hosted reset", "local reset", "replaying reconnect", "overflow digest"] as const) {
  const reloads = scenario === "hosted reset";
  test(`an inbox ${scenario} ${reloads ? "reloads" : "keeps"} the page`, async ({ page }) => {
    const state = readState();
    const board = await createBoard(state, "inbox-resume");
    const reader = await newAgent(state, "inbox-resume", "human");
    await joinBoard(state, board, reader);
    if (scenario !== "local reset") await page.route("**/api/v1/hello", async (route) => {
      const response = await route.fetch();
      const json = await response.json();
      json.manifest.features.push("board.join_requires_grant");
      await route.fulfill({ response, json });
    });

    let release!: () => void;
    const held = new Promise<void>((resolve) => { release = resolve; });
    const stream = (url: URL) => url.pathname === "/api/v1/inbox/events";
    await page.route(stream, async (route) => {
      await held;
      if (scenario === "replaying reconnect") return route.abort();
      const after = route.request().headers()["last-event-id"];
      let body = 'event: reset\ndata: {"reason":"snapshot_required"}\n\n';
      if (scenario === "overflow digest") {
        const { events: [event] } = await rpc(state, "inbox_after", { after, limit: 1 }, reader);
        event.data.message.topic = "overflow";
        body = `id: ${event.cursor}\nevent: ${event.kind}\ndata: ${JSON.stringify(event)}\n\n`;
      }
      await route.fulfill({ contentType: "text/event-stream", body });
    }, { times: 1 });
    const first = page.waitForRequest((request) => stream(new URL(request.url())));
    try {
      await openBoard(page, state, board, reader);
      const after = (await first).headers()["last-event-id"];
      await markDocument(page);
      const reset = scenario.endsWith("reset");
      if (!reset) await rpc(state, "send_message", { recipients: [reader.agent.name], body: "Inbox replay message" });
      if (reloads) {
        const navigation = page.waitForRequest(
          (request) => request.isNavigationRequest() && request.frame() === page.mainFrame(), { timeout: 8_000 },
        );
        release();
        await navigation;
        await expect(page.getByText("A board is no longer available to you. Reload the page to continue.", { exact: true })).toBeVisible();
        return;
      }
      const replaying = scenario === "replaying reconnect";
      const resumed = page.waitForRequest((request) => {
        if (!request.url().endsWith("/api/v1/rpc")) return false;
        const call = request.postDataJSON();
        return replaying ? call.method === "inbox_after" && call.params.after === after : call.method === "list_inbox";
      });
      release();
      await resumed;
      await inboxReady(page, reset ? 0 : 1);
      await stillSameDocument(page);
    } finally {
      release();
    }
  });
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
  return { reader, commenter, board, reference, itemId: created.item.id };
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

  await panel(page).getByRole("button", { name: "Close inbox" }).click();
  const other = await createBoard(state, "inbox-other");
  await openBoard(page, state, other, reader);
  await openPanel(page);
  await expect(comment.locator(".inbox-subject-ref")).toHaveText(reference);
  await expect(comment.locator(".inbox-subject")).toHaveAttribute("title", new RegExp(reference));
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

function pause() {
  let release = () => {};
  const pending = new Promise<void>((resolve) => { release = resolve; });
  return { pending, release };
}

async function renamedNotice(page: Page, elsewhere = false) {
  const state = readState();
  const { reader, commenter, board, itemId, reference } = await subscribedTask(state);
  await rpc(state, "add_comment", { item: reference, body: "Comment in the notification." }, commenter);
  await rpc(state, "update_item", { item: reference, title: "Current title" });
  await openBoard(page, state, elsewhere ? await createBoard(state, "inbox-other") : board, reader);
  await inboxReady(page, 1);
  await openPanel(page);
  const row = items(page).and(page.locator('[data-topic="comment"]'));
  const opened = panel(page).getByTestId("inbox-message");
  const title = opened.locator(".inbox-item-title");
  const link = opened.getByTestId("inbox-ref");
  await row.click();
  await expect(title).toHaveText("Current title");
  await expect(link).toHaveText(`Open ${reference}`);
  return { state, reader, board, itemId, row, opened, title, link };
}

test("membership removal hides fetched item details while the message is re-read", async ({ page }) => {
  const { state, reader, board, opened, title, link } = await renamedNotice(page, true);
  const read = pause();
  let pending = false;
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method !== "read_messages") return route.continue();
    pending = true;
    await read.pending;
    await route.fulfill({ json: { ok: true, result: { messages: [] } } });
  });
  try {
    await rpc(state, "remove_member", { board, agent: reader.agent.id });
    await expect.poll(() => pending).toBe(true);
    await expect(title).toHaveCount(0);
    await expect(link).toHaveCount(0);
    await expect(opened).toBeVisible();
  } finally {
    read.release();
  }
  await expect(opened.getByRole("alert")).toHaveText("Could not open this message.");
  await expect(title).toHaveCount(0);
  await expect(link).toHaveCount(0);
});

test("failed and pending Inbox reads keep fetched item details hidden", async ({ page }) => {
  const { itemId, row, opened, title, link } = await renamedNotice(page);
  const read = pause();
  const item = pause();
  let retrying = false;
  let pendingRead = false;
  let pendingItem = false;
  let itemReads = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const call = route.request().postDataJSON();
    if (call?.method === "read_messages") {
      if (!retrying) return route.fulfill({ status: 503, json: {
        ok: false, error: { code: "unavailable", message: "Try again", retryable: true },
      } });
      pendingRead = true;
      await read.pending;
    }
    if (call?.method === "get_item" && call.params.item === itemId) {
      itemReads++;
      pendingItem = true;
      await item.pending;
    }
    return route.continue();
  });
  try {
    await opened.getByTestId("inbox-back").click();
    await row.click();
    await expect(opened.getByRole("alert")).toHaveText("Could not refresh this message.");
    await expect(opened.getByTestId("message-body")).toHaveText("Comment in the notification.");
    await expect(title).toHaveCount(0);
    await expect(link).toHaveCount(0);

    retrying = true;
    await opened.getByRole("button", { name: "Retry" }).click();
    await expect.poll(() => pendingRead).toBe(true);
    await expect(title).toHaveCount(0);
    await expect(link).toHaveCount(0);
    read.release();

    await expect.poll(() => pendingItem).toBe(true);
    await expect(title).toHaveCount(0);
    await expect(link).toHaveCount(0);
    item.release();
    await expect(title).toHaveText("Current title");
    await expect(link).toBeVisible();
    expect(itemReads).toBe(1);
  } finally {
    read.release();
    item.release();
  }
});

test("the Inbox row and tooltip update when the named references arrive", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "inbox-table-reader", "human");
  const sender = await newAgent(state, "inbox-table-sender");
  const board = await createBoard(state, "inbox-table");
  const subject = `Literal ${"a".repeat(31)}&copy;${"b".repeat(31)}`;
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject, body: "Plain text" }, sender);
  const table = pause();
  await page.route("**/assets/tokenEntities-*.js", async (route) => {
    await table.pending;
    await route.continue();
  });
  try {
    await openBoard(page, state, board, reader);
    await openPanel(page);
    const row = items(page).locator(".inbox-subject");
    await expect(row).toHaveText("Literal …");
    await expect(row).toHaveAttribute("title", "Literal …");
    table.release();
    await expect(row).toHaveText(subject);
    await expect(row).toHaveAttribute("title", subject);
  } finally {
    table.release();
  }
});

test("Mark all read clears the unread count and keeps Escape closing the panel", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "inbox-mark-all-reader", "human");
  const sender = await newAgent(state, "inbox-mark-all-sender");
  const board = await createBoard(state, "inbox-mark-all");
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: "One", body: "First" }, sender);
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: "Two", body: "Second" }, sender);
  await openBoard(page, state, board, reader);
  await inboxReady(page, 2);
  await openPanel(page);
  await panel(page).getByTestId("inbox-mark-all").click();
  await expect(panel(page).getByTestId("inbox-unread")).toHaveText("0 unread");
  await expect(badge(page)).toHaveAttribute("data-unread", "0");
  await expect.poll(() => unread(state, reader)).toBe(0);
  await page.keyboard.press("Escape");
  await expect(panel(page)).toHaveCount(0);
  await expect(badge(page)).toBeFocused();
});
