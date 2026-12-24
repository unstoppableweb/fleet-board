import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { admin, authorize, blockLiveUpdates, boardUrl, column, createBoard, createTask, getItem, joinBoard, newAgent, openBoard, readState, rpc, waitForDrag } from "../helpers";
import { E2E_HUMAN } from "../rpc";

const signedIn = (page: Page) => page.locator('[data-testid="signed-in"]');
const signedOut = (page: Page) => page.locator('[data-testid="signed-out"]');
const waitingEntry = (page: Page) => page.locator('[data-testid="waiting-toggle"]');

/** Lifts the focused card, moves it one column right and drops it: one move_item request. */
async function keyboardMoveRight(page: Page, reference: string): Promise<void> {
  const card = page.locator(`article.card[data-ref="${reference}"]`);
  await waitForDrag(card);
  await card.focus();
  await card.press("Shift+Space");
  await card.press("ArrowRight");
  await card.press("Space");
}

async function storedToken(page: Page): Promise<boolean> {
  return page.evaluate(() => localStorage.getItem("board.token") !== null);
}

test("the header shows the signed-in human agent on the picker and the board", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "whoami");
  const created = await createTask(state, board, "Made by the human", { status: "Backlog" });
  expect(created.item.created_by.name).toBe(E2E_HUMAN);

  await authorize(page, state);
  await page.goto(`${state.httpUrl}/`);
  await expect(page.locator(`a.board-item[data-slug="${board}"]`)).toBeVisible();
  await expect(signedIn(page).locator(".signed-in-name")).toHaveText(E2E_HUMAN);
  await expect(signedIn(page).locator(".signed-in-kind")).toHaveText("human");
  await expect(signedIn(page)).toHaveAttribute("data-kind", "human");

  await page.goto(`${state.httpUrl}/#/b/${encodeURIComponent(board)}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await expect(signedIn(page).locator(".signed-in-name")).toHaveText(E2E_HUMAN);
});

test("a rotated token shows the new-link view on the next request", async ({ page }) => {
  const state = readState();
  const human = await newAgent(state, "rotated", "human");
  const board = await createBoard(state, "rotate");
  const created = await createTask(state, board, "Moved after rotation", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  // A member, so the UI lets it drag (non-members join first).
  await joinBoard(state, board, human);
  // No event stream: the only request after the rotation is the move below.
  await blockLiveUpdates(page);
  await authorize(page, state, human);
  await page.goto(`${state.httpUrl}/#/b/${encodeURIComponent(board)}`);
  await expect(page.locator('main.board[data-loaded="true"][data-member="true"]')).toBeVisible();
  await expect(signedIn(page).locator(".signed-in-name")).toHaveText(human.agent.name);

  // The local administrator rotates the agent's token; the new one is discarded unread.
  await admin(state, "rotate_agent_token", { agent: human.agent.id });
  const moves: number[] = [];
  page.on("response", (response) => {
    const request = response.request();
    if (request.url().endsWith("/api/v1/rpc") && request.postData()?.includes('"move_item"')) moves.push(response.status());
  });
  await keyboardMoveRight(page, reference);

  await expect(page.locator('[data-testid="unauthorized"]')).toContainText(
    "Run board web --as <your human agent> for a new link.",
  );
  await expect.poll(() => moves).toEqual([401]);
  expect(await storedToken(page), "the rejected token was forgotten").toBe(false);
  const backlogTask = await getItem(state, reference);
  expect(backlogTask.item.version).toBe(created.item.version);
});

test("rotating the token of an open, live board ends its session", async ({ page }) => {
  const state = readState();
  const human = await newAgent(state, "live-rotated", "human");
  const board = await createBoard(state, "rotate-live");
  await openBoard(page, state, board, human);

  // Rotation closes the agent's streams; the reconnect is refused.
  await admin(state, "rotate_agent_token", { agent: human.agent.id });
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible({ timeout: 15_000 });
  expect(await storedToken(page), "the rejected token was forgotten").toBe(false);
});

test("a forbidden move shows a short not-allowed toast and keeps the session", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "forbidden");
  const created = await createTask(state, board, "Refused move", { status: "Backlog" });
  const reference = `${board}#${created.item.number}`;
  await openBoard(page, state, board);
  // Nothing the UI does is refused to a human agent in this phase, so the
  // daemon's 403 body is stubbed for this one request.
  await page.route("**/api/v1/rpc", async (route) => {
    if (!route.request().postData()?.includes('"move_item"')) return route.fallback();
    await route.fulfill({
      status: 403,
      contentType: "application/json",
      body: JSON.stringify({ ok: false, error: { code: "forbidden", message: "forbidden", retryable: false } }),
    });
  });
  await keyboardMoveRight(page, reference);

  await expect(page.locator('[data-testid="forbidden"]')).toHaveText("Not allowed: this agent may not do that.");
  await expect(page.locator('[data-testid="toast"]')).toHaveCount(0);
  await expect(column(page, "Backlog").locator(`article.card[data-ref="${reference}"]`)).toBeVisible();
  await expect(page.locator('[data-testid="unauthorized"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live");
  expect(await storedToken(page)).toBe(true);
});

// A tab whose token is stored but whose hello never answered (the daemon
// restarting while it loaded) used to stay without an identity for good.
test("a tab whose hello fails shows Reconnecting… with no views, and mounts them once hello answers", async ({ page }) => {
  // PR #93 gate re-check 2: no view mounts and no board data request goes out until a hello has
  // answered (and named a human agent). Before, the views mounted signed out ("Reconnecting…").
  const state = readState();
  const board = await createBoard(state, "hello-down");
  let dataCalls = 0;
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith("/api/v1/") && path !== "/api/v1/hello") dataCalls += 1;
  });
  await page.route("**/api/v1/hello", (route) => route.abort());
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  const gate = page.locator('[data-testid="connecting"]');
  await expect(gate).toHaveAttribute("data-state", "reconnecting", { timeout: 15_000 });
  await expect(gate).toHaveText("Reconnecting…");
  await expect(page.locator("main.board")).toHaveCount(0);
  await expect(signedIn(page)).toHaveCount(0);
  expect(dataCalls, "no board data was asked for").toBe(0);

  // The daemon answers again: the next try mounts the views, signed in.
  await page.unroute("**/api/v1/hello");
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(signedIn(page)).toBeVisible();
});

test("a tab heals signed in without a reload once hello answers again", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "hello-back");
  let down = true;
  await page.route("**/api/v1/hello", (route) => (down ? route.abort() : route.fallback()));
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  // No views until hello answers (PR #93 gate re-check 2): the reconnecting screen.
  await expect(page.locator('[data-testid="connecting"]')).toHaveAttribute("data-state", "reconnecting", { timeout: 15_000 });
  await expect(page.locator("main.board")).toHaveCount(0);
  // Marks this document: a reload would lose it.
  await page.evaluate(() => {
    (window as unknown as { stillHere?: boolean }).stillHere = true;
  });

  down = false;
  // The backoff retries on its own; nothing here reloads or refocuses the tab.
  await expect(signedIn(page).locator(".signed-in-name")).toHaveText(E2E_HUMAN, { timeout: 15_000 });
  await expect(signedOut(page)).toHaveCount(0);
  await expect(waitingEntry(page)).not.toHaveAttribute("aria-disabled", "true");
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  expect(await page.evaluate(() => (window as unknown as { stillHere?: boolean }).stillHere)).toBe(true);
});

test("a hello that names no agent shows Not signed in, with how to sign in", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "hello-anonymous");
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as Record<string, unknown>;
    delete welcome.agent;
    await route.fulfill({ response, json: welcome });
  });
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });

  const chip = signedOut(page);
  await expect(chip).toHaveAttribute("data-state", "signed-out");
  await expect(chip).toHaveText("Not signed in");
  await expect(waitingEntry(page)).toHaveAttribute("aria-disabled", "true");
  await expect(waitingEntry(page)).toHaveAttribute("title", "Sign in to see what waits on you.");

  await chip.click();
  const panel = page.locator('[data-testid="sign-in-panel"]');
  await expect(panel.locator('[data-testid="sign-in-command"]')).toHaveText("board web --as <your human agent>");
  await panel.locator('[data-testid="sign-in-copy"]').click();
  await expect(panel.locator('[data-testid="sign-in-copied"]')).toHaveText(/^(Copied\.|Select the command to copy it\.)$/);
  await page.keyboard.press("Escape");
  await expect(panel).toHaveCount(0);
});
