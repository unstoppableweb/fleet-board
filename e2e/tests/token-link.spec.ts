import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { pickItemAction, authorize, boardUrl, createBoard, createTask, joinBoard, newAgent, openBoard, readState, rpc, upload } from "../helpers";

// `board web` prints `<url>/#token=…`. Pasted into a tab already on that
// origin, it is only a fragment change: no reload, so the UI must notice it.
async function pasteLink(page: Page, token: string): Promise<void> {
  await page.evaluate((value) => {
    location.hash = `#token=${encodeURIComponent(value)}`;
  }, token);
}

async function markDocument(page: Page): Promise<void> {
  await page.evaluate(() => {
    (window as unknown as { e2eSameDocument: boolean }).e2eSameDocument = true;
  });
}

async function sameDocument(page: Page): Promise<boolean> {
  return page.evaluate(() => (window as unknown as { e2eSameDocument?: boolean }).e2eSameDocument === true);
}

/** Resolves when no token lock is held or pending: what the tab queued on it has run, and what storage holds then is final. */
async function lockQueueIdle(page: Page): Promise<void> {
  await expect
    .poll(() => page.evaluate(async () => { const q = await navigator.locks.query(); return [...(q.held ?? []), ...(q.pending ?? [])].filter((l) => l.name === "board.token").length; }))
    .toBe(0);
}

/** The tab has settled: its token lock queue is idle and two frames have drawn, so a write or a dialog change that was going to happen has happened. */
async function settled(page: Page): Promise<void> {
  await lockQueueIdle(page);
  await page.evaluate(() => new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
}

test("startup without a token clears the old access notice before sign-in", async ({ page }) => {
  const state = readState();
  await page.addInitScript(() => {
    if (!localStorage.getItem("board.token")) {
      sessionStorage.setItem("boardAccessEnd", String(Date.now()));
      sessionStorage.setItem("boardAccessEndPending", "1");
    }
  });
  await page.goto(state.httpUrl);
  await expect(page.getByTestId("unauthorized")).toBeVisible();
  expect(await page.evaluate(() => sessionStorage.getItem("boardAccessEndPending"))).toBeNull();
  expect(await page.evaluate(() => sessionStorage.getItem("boardAccessEnd"))).toMatch(/^\d+$/);
  await page.evaluate((token) => localStorage.setItem("board.token", token), state.token);
  await page.reload();
  await expect(page.getByTestId("signed-in")).toBeVisible();
});

test("the access-end notice strips sign-in tokens from the address and history", async ({ page }) => {
  const state = readState();
  const other = await newAgent(state, "notice-paste", "human");
  await authorize(page, state);
  await page.addInitScript(() => sessionStorage.setItem("boardAccessEndPending", "1"));
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const welcome = (await response.json()) as { manifest: { features: string[] } };
    welcome.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json: welcome });
  });
  await page.goto(state.httpUrl);
  const notice = page.getByRole("alert");
  await expect(notice).toHaveText("A board is no longer available to you. Reload the page to continue.");
  await markDocument(page);

  const history = await page.context().newCDPSession(page);
  const before = await history.send("Page.getNavigationHistory");
  let pastedRequests = 0;
  page.on("request", (request) => {
    if (request.headers().authorization === `Bearer ${other.token}`) pastedRequests += 1;
  });
  await pasteLink(page, other.token);
  await settled(page);
  const after = await history.send("Page.getNavigationHistory");
  await history.detach();

  expect(page.url().includes("token=") || page.url().includes(other.token), "token in address").toBe(false);
  expect(after.entries.length).toBe(before.entries.length + 1);
  expect(after.entries.some(({ url }) => url.includes("token=") || url.includes(other.token)), "token in history").toBe(false);
  expect(await storedIs(page, state.token)).toBe(true);
  expect(pastedRequests).toBe(0);
  expect(await sameDocument(page)).toBe(true);
  await expect(notice).toBeVisible();
});

test("a link pasted into an unauthorized tab adopts the new token without a reload", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "paste");
  await page.goto(`${state.httpUrl}/#token=stale-token`);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await markDocument(page);

  const hellos: string[] = [];
  page.on("request", (request) => {
    if (request.url().endsWith("/api/v1/hello")) hellos.push(request.headers().authorization ?? "");
  });
  await pasteLink(page, state.token);

  await expect(page.locator(`a.board-item[data-slug="${board}"]`)).toBeVisible();
  // Booleans only: a failing assertion must never print the token.
  expect(page.url().includes("token="), "the token was stripped from the address bar").toBe(false);
  expect(await sameDocument(page)).toBe(true);
  expect(hellos.length, "one hello after the paste").toBe(1);
  expect(hellos[0] === `Bearer ${state.token}`, "hello used the pasted token").toBe(true);
  const stored = await page.evaluate((token) => localStorage.getItem("board.token") === token, state.token);
  expect(stored, "the pasted token was stored").toBe(true);
});

test("a link pasted into an open board re-runs hello and the load with the new token", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "repaste");
  await openBoard(page, state, board);
  await markDocument(page);

  const requests: string[] = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.pathname === "/api/v1/hello") requests.push("hello");
    if (url.pathname === "/api/v1/rpc") requests.push(JSON.parse(request.postData() ?? "{}").method);
  });
  await pasteLink(page, state.token);

  // The link has no route: the tab lands on the picker, freshly loaded.
  await expect(page.locator(`a.board-item[data-slug="${board}"]`)).toBeVisible();
  expect(page.url().includes("token="), "the token was stripped from the address bar").toBe(false);
  expect(await sameDocument(page)).toBe(true);
  // The old board view may have had a request in flight when the link was
  // pasted (a column page), so only the order after the new hello matters.
  const hello = requests.indexOf("hello");
  expect(hello, "a hello after the paste").toBeGreaterThanOrEqual(0);
  expect(requests.slice(hello + 1), "the picker loaded after the hello").toContain("list_boards");

  await page.locator(`a.board-item[data-slug="${board}"]`).click();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live");
  expect(requests).toContain("get_board_view");
});

// A `#token=` link never switches who a signed-in tab is
// without asking. It is adopted silently only with no token stored (or a
// rejected one), or the same token; otherwise the tab asks, naming both
// agents, and staying is the default. Booleans only: no token is printed.
const switchDialog = (page: Page) => page.locator('[data-testid="token-switch"]');
const isHello = (url: string): boolean => new URL(url).pathname === "/api/v1/hello";
/** Two animation frames: what the page queued on the last answer has rendered. */
const settle = (page: Page): Promise<void> => page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
const storedIs = (page: Page, token: string): Promise<boolean> => page.evaluate((t) => localStorage.getItem("board.token") === t, token);

test("first use: a link opened with no token stored is adopted silently and stripped from the address", async ({ page }) => {
  const state = readState();
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(state.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(page.url().includes("token="), "the token was stripped from the address bar").toBe(false);
  expect(await storedIs(page, state.token), "the token was stored").toBe(true);
  await expect(switchDialog(page)).toHaveCount(0);
});

test("the same token as stored: no prompt", async ({ page }) => {
  const state = readState();
  await authorize(page, state);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(state.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await expect(switchDialog(page)).toHaveCount(0);
  expect(page.url().includes("token=")).toBe(false);
});

test("another agent's link pasted into a signed-in tab asks first; staying (the default) keeps the identity and drops the token", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "switch-stay");
  const other = await newAgent(state, "switch-other", "human");
  await openBoard(page, state, board);
  await markDocument(page);
  let sessionsWithPasted = 0;
  page.on("request", (request) => {
    // `hello` with the pasted token names the agent; an RPC with it would be a session.
    if (request.url().endsWith("/api/v1/rpc") && request.headers().authorization === `Bearer ${other.token}`) sessionsWithPasted += 1;
  });
  await pasteLink(page, other.token);

  await expect(switchDialog(page)).toBeVisible();
  expect(page.url().includes("token="), "the token left the address at once").toBe(false);
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await expect(switchDialog(page)).toContainText(state.agent.name);
  await expect(page.locator('[data-testid="token-switch-stay"]')).toBeFocused();
  // Escape stays.
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, state.token), "the current token stays stored").toBe(true);
  expect(await storedIs(page, other.token), "the pasted token was not stored").toBe(false);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  expect(page.url().includes("token=")).toBe(false);
  expect(sessionsWithPasted, "no session was started with the pasted token").toBe(0);
  expect(await sameDocument(page)).toBe(true);

  // Stay by its button too.
  await pasteLink(page, other.token);
  await page.locator('[data-testid="token-switch-stay"]').click();
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, state.token)).toBe(true);
  // A click on the backdrop stays, and so does Enter on the default button.
  await pasteLink(page, other.token);
  await expect(switchDialog(page)).toBeVisible();
  await page.mouse.click(4, 4);
  await expect(switchDialog(page)).toHaveCount(0);
  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="token-switch-stay"]')).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, state.token)).toBe(true);
  expect(await storedIs(page, other.token)).toBe(false);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(sessionsWithPasted, "no session was started with the pasted token").toBe(0);
});

test("another agent's link opened in a tab with a token stored asks first; Sign in switches to it", async ({ page }) => {
  const state = readState();
  const other = await newAgent(state, "switch-confirm", "human");
  await authorize(page, state);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(other.token)}`);
  await expect(switchDialog(page)).toBeVisible({ timeout: 15_000 });
  expect(page.url().includes("token=")).toBe(false);
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await expect(switchDialog(page)).toContainText(state.agent.name);
  expect(await storedIs(page, state.token), "nothing is stored before the choice").toBe(true);
  await page.locator('[data-testid="token-switch-confirm"]').click();
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  // Stored under the token's Web Lock, after the switch shows: waited for.
  await expect.poll(() => storedIs(page, other.token), { message: "the chosen token is stored" }).toBe(true);
});

test("a link whose token is not valid says so and keeps the current identity", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "switch-invalid");
  await openBoard(page, state, board);
  await pasteLink(page, "not-a-valid-token");
  await expect(switchDialog(page)).toContainText("isn't valid");
  await expect(page.locator('[data-testid="token-switch-confirm"]')).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, state.token)).toBe(true);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
});

// A pasted link would sign the tab in as someone else (a new session remounts
// every view). With an unsaved settings draft the page asks first, and Keep
// editing must leave no trace of the pasted token: not in the address, not
// stored, no new session.
test("a link pasted over an unsaved settings draft: Keep editing drops the token and keeps the session and the draft", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "paste-draft");
  const other = await newAgent(state, "paste-other", "human");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await page.locator('[data-testid="general-name"]').fill("Unsaved name");
  await markDocument(page);
  let hellos = 0;
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/api/v1/hello") hellos += 1;
  });

  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  // Booleans only: a failing assertion must never print a token.
  expect(page.url().includes("token="), "the token left the address at once").toBe(false);
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(page.locator('[data-testid="confirm"]')).toHaveCount(0);

  expect(page.url().includes("token="), "no token in the address").toBe(false);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  const storage = await page.evaluate(
    ({ pasted, current }) => ({ pastedStored: localStorage.getItem("board.token") === pasted, currentStored: localStorage.getItem("board.token") === current }),
    { pasted: other.token, current: state.token },
  );
  expect(storage.pastedStored, "the pasted token was not stored").toBe(false);
  expect(storage.currentStored, "the current token stays stored").toBe(true);
  expect(hellos, "no new session").toBe(0);
  expect(await sameDocument(page)).toBe(true);
  await expect(page.locator('[data-testid="general-name"]')).toHaveValue("Unsaved name");
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit");
});

// Both rules in order: unsaved changes first (Discard goes on), then the
// switch question; staying keeps the identity, and the
// pasted token is never stored.
test("a link for another agent pasted over an unsaved settings draft: Discard, then the switch question; Stay keeps the identity", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "paste-draft-switch");
  const other = await newAgent(state, "paste-switch", "human");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await page.locator('[data-testid="general-name"]').fill("Unsaved name");

  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await expect(switchDialog(page)).toHaveCount(0);
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(switchDialog(page)).toBeVisible();
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(page.url().includes("token=")).toBe(false);
  expect(await storedIs(page, other.token), "the pasted token was not stored").toBe(false);
  expect(await storedIs(page, state.token), "the current token stays stored").toBe(true);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
});

// The page opens at `hash` without Playwright
// normalising it (malformed escapes stay as typed), and a link's token never
// appears in `page.goto`'s URL, so a navigation error can't print it. The
// hash is set on the first load only, never again on a reload.
async function openAt(page: Page, url: string, hash: string): Promise<void> {
  const once = `e2e-open-at-${Math.random()}`;
  await page.addInitScript(
    ([h, key]) => {
      try {
        if (sessionStorage.getItem(key) !== null) return;
        sessionStorage.setItem(key, "1");
      } catch {
        // No session storage: set the hash on every load.
      }
      history.replaceState(null, "", location.pathname + h);
    },
    [hash, once],
  );
  await page.goto(url);
}
const tokenInAddress = (page: Page, tokens: string[]): Promise<boolean> => page.evaluate((ts) => ts.some((t) => location.href.includes(t)) || /token=/i.test(location.href), tokens);

test("two tabs: a link for the agent another tab switched to still asks in a tab that is still the first agent (C3)", async ({ page, context }) => {
  const state = readState();
  const board = await createBoard(state, "two-tabs");
  const other = await newAgent(state, "two-tabs-b", "human");
  await openBoard(page, state, board);
  const second = await context.newPage();
  await second.goto(state.httpUrl);
  await expect(second.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await pasteLink(second, other.token);
  await second.locator('[data-testid="token-switch-confirm"]').click();
  await expect(second.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  // Shared storage now holds the second agent's token; the first tab is still the first agent.
  expect(await storedIs(page, other.token)).toBe(true);
  // The first tab's own link: adopted without asking, and it never writes its
  // token over the other tab's newer one (PR #93 gate).
  await pasteLink(page, state.token);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await settled(page);
  expect(await storedIs(page, other.token), "the tab's own link left the other tab's token stored").toBe(true);
  await pasteLink(page, other.token);
  await expect(switchDialog(page)).toBeVisible();
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await page.keyboard.press("Escape");
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await tokenInAddress(page, [state.token, other.token])).toBe(false);

  // The first tab's token is rejected from now on (in that tab only). Its 401
  // must not remove the token the second tab stored, and a link it then opens
  // asks rather than overwriting that token.
  await page.route("**/api/v1/**", async (route) => {
    if (route.request().headers().authorization === `Bearer ${state.token}`) {
      await route.fulfill({ status: 401, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unauthorized", message: "unauthorized", retryable: false } }) });
    } else await route.fallback();
  });
  await page.evaluate(() => (location.hash = "#/unified"));
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await page.goBack();
  await expect(page.getByTestId("unauthorized")).toBeVisible();
  await page.goForward();
  await expect(page.getByTestId("unauthorized")).toBeVisible();
  expect(await storedIs(page, other.token), "a stale tab's 401 left the other tab's token stored").toBe(true);
  const third = await newAgent(state, "two-tabs-c", "human");
  await pasteLink(page, third.token);
  await expect(switchDialog(page)).toBeVisible();
  await expect(switchDialog(page)).toContainText(third.agent.name);
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, other.token), "the link did not overwrite the other tab's token").toBe(true);
  await second.reload();
  await expect(second.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  await second.close();
});

test("a link with several tokens is not valid: every one is stripped and none is adopted (C1)", async ({ page }) => {
  const state = readState();
  const other = await newAgent(state, "dup-tokens", "human");
  await authorize(page, state);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(other.token)}&token=${encodeURIComponent(state.token)}&token=${encodeURIComponent(other.token)}`);
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  await expect(page.locator('[data-testid="token-switch-confirm"]')).toHaveCount(0);
  await page.keyboard.press("Escape");
  expect(await tokenInAddress(page, [state.token, other.token])).toBe(false);
  expect(await storedIs(page, state.token)).toBe(true);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
});

// Each token leaves its history entry while that entry is
// the current one (popstate fires inside the `location.hash =` that made it),
// so links set in one go leave no entry holding a token: Back and Forward
// later never find one (not even before the app sees the arrival), and never
// revive a candidate the tab already dropped. Only the newest link is asked
// about.
test("rapid pastes over an unsaved draft never put a token back in the address, nor leave one in history for Back and Forward", async ({ page }) => {
  await page.addInitScript(() => {
    // Every address the tab arrives at, as it arrives: this listener runs before the app's.
    const w = window as unknown as { e2eArrivals: string[] };
    w.e2eArrivals = [];
    addEventListener("popstate", () => w.e2eArrivals.push(location.href));
  });
  const state = readState();
  const board = await createBoard(state, "rapid-paste");
  const other = await newAgent(state, "rapid-other", "human");
  const third = await newAgent(state, "rapid-third", "human");
  const tokens = [state.token, other.token, third.token];
  await authorize(page, state);
  // Entries of the app's own before the pastes: the picker, the board, its settings.
  await page.goto(state.httpUrl);
  await page.locator(`a.board-item[data-slug="${board}"]`).click();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await page.locator('[data-testid="board-settings-open"]').click();
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await page.locator('[data-testid="general-name"]').fill("Unsaved name");
  let pastedHellos = 0;
  page.on("request", (request) => {
    const auth = request.headers().authorization;
    if (new URL(request.url()).pathname === "/api/v1/hello" && (auth === `Bearer ${other.token}` || auth === `Bearer ${third.token}`)) pastedHellos += 1;
  });
  await page.evaluate(({ a, b, c }) => {
    location.hash = `#token=${encodeURIComponent(a)}`;
    location.hash = `#token=${encodeURIComponent(b)}`;
    location.hash = `#token=${encodeURIComponent(c)}`;
  }, { a: state.token, b: third.token, c: other.token });
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await settled(page);
  expect(await tokenInAddress(page, tokens), "no token in the address").toBe(false);
  await page.locator('[data-testid="confirm-cancel"]').click();
  expect(await tokenInAddress(page, tokens)).toBe(false);
  expect(await storedIs(page, state.token)).toBe(true);
  await expect(page.locator('[data-testid="general-name"]')).toHaveValue("Unsaved name");
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));

  // Saved, so moving on asks nothing. Back, Back, Forward: no stop holds a
  // token, before or after the app handled it, and nothing is asked again.
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  await page.evaluate(() => ((window as unknown as { e2eArrivals: string[] }).e2eArrivals = []));
  const stop = async (where: RegExp, view: string): Promise<void> => {
    await expect(page).toHaveURL(where);
    await expect(page.locator(view)).toBeVisible();
    await settled(page);
    expect(pastedHellos, "no pasted token was asked about").toBe(0);
    expect(await tokenInAddress(page, tokens), "no token in the address").toBe(false);
    const arrivedWithToken = await page.evaluate(() => (window as unknown as { e2eArrivals: string[] }).e2eArrivals.some((url) => /token=/i.test(url)));
    expect(arrivedWithToken, "no entry the tab arrived at held a token").toBe(false);
    await expect(switchDialog(page)).toHaveCount(0);
    await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  };
  await page.goBack();
  await stop(new RegExp(`#/b/${board}$`), 'main.board[data-loaded="true"]');
  await page.goBack();
  await stop(/\/$/, "main.picker");
  await page.goForward();
  await stop(new RegExp(`#/b/${board}$`), 'main.board[data-loaded="true"]');
  // On through Settings into the pasted entries left ahead as Forward (PR
  // #93 review run 1): none holds a token, none revives a candidate.
  await page.goForward();
  await stop(new RegExp(`#/b/${board}/settings$`), '[data-testid="board-settings"]');
  let visited = 0;
  const position = (): Promise<number | null> => page.evaluate(() => (history.state as { i?: number } | null)?.i ?? null);
  for (let k = 0; k < 3; k += 1) {
    const before = await page.evaluate(() => history.length);
    const from = await position();
    await page.goForward().catch(() => null);
    await settled(page);
    // A real move: the entry's recorded position changed.
    if ((await position()) === from) break;
    visited += 1;
    expect(pastedHellos, `pasted entry ${k + 1}: no pasted token was asked about`).toBe(0);
    expect(await tokenInAddress(page, tokens), `pasted entry ${k + 1}: no token in the address`).toBe(false);
    const arrivedWithToken = await page.evaluate(() => (window as unknown as { e2eArrivals: string[] }).e2eArrivals.some((url) => /token=/i.test(url)));
    expect(arrivedWithToken, `pasted entry ${k + 1}: arrived without a token`).toBe(false);
    await expect(switchDialog(page)).toHaveCount(0);
    await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
    expect(await page.evaluate(() => history.length) === before, "no entry added").toBe(true);
  }
  expect(visited === 3, "all three pasted entries were stepped through").toBe(true);
  expect(pastedHellos, "no pasted token was asked about").toBe(0);
  expect(await storedIs(page, state.token)).toBe(true);
});

// PR #88 review run 1: a refused pasted link is undone like any refused new
// entry (its own entry, without a token, stays ahead as Forward), so no copy
// of the page's address is left behind. With a copy, Back between the twins
// fired no hashchange, the tab's position drifted, and a later refused Back
// was undone, and redone on Discard, by the wrong distance.
test("a refused pasted link leaves no duplicate entry: one Back leaves the page, and a refused Back is undone and redone by its distance", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "no-twin");
  const other = await newAgent(state, "no-twin-b", "human");
  await openBoard(page, state, board);
  await page.locator('[data-testid="board-settings-open"]').click();
  const settings = page.locator('[data-testid="board-settings"]');
  const confirm = page.locator('[data-testid="confirm"]');
  await expect(settings).toHaveAttribute("data-access", "edit");
  await page.locator('[data-testid="general-name"]').fill("Draft name");
  await pasteLink(page, other.token);
  await expect(confirm).toBeVisible();
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(confirm).toHaveCount(0);
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await page.locator('[data-testid="general-save"]').click();
  await expect(page.locator('[data-testid="general-saved"]')).toBeVisible();
  // One Back leaves the page: no copy of its address stayed behind.
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
  await expect(settings).toHaveCount(0);
  await page.goForward();
  await expect(settings).toHaveAttribute("data-section", "general");

  // A refused Back is undone; Discard then lands where Back would have gone.
  await page.locator('[data-testid="settings-nav"][data-section="instructions"]').click();
  await expect(settings).toHaveAttribute("data-section", "instructions");
  await page.locator('[data-testid="settings-instructions-edit"]').click();
  await page.locator('[data-testid="instructions-editor"]').fill("An unsaved draft");
  await page.goBack();
  await expect(confirm).toBeVisible();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings/instructions$`));
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings$`));
  await expect(settings).toHaveAttribute("data-section", "general");
  // The tab's position matches the history: Back reaches the board view, and Forward twice the instructions.
  await page.goBack();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
  await page.goForward();
  await expect(settings).toHaveAttribute("data-section", "general");
  await page.goForward();
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/settings/instructions$`));
  expect(await storedIs(page, other.token)).toBe(false);
});

// Every editor holding a draft registers with one
// unsaved-changes guard, so a session switch (which remounts every view)
// asks first and names the drafts, as Linear asks before an unsaved comment
// is left. Keep editing keeps the draft and the identity; Discard goes on
// (here to the switch question, then the switch).
test("a comment draft and the create form ask before a link switches identity: Keep editing keeps the draft, Discard switches", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "draft-guard");
  await createTask(state, board, "Plan");
  const other = await newAgent(state, "draft-guard-b", "human");
  await joinBoard(state, board, other);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const confirm = page.locator('[data-testid="confirm"]');
  const signedIn = page.locator('[data-testid="signed-in"]');
  const comment = page.locator('[data-testid="item-panel"] [data-testid="comment-text"]');
  await comment.fill("Half a thought");
  await pasteLink(page, other.token);
  await expect(confirm).toBeVisible();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("a comment");
  await expect(switchDialog(page)).toHaveCount(0);
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(confirm).toHaveCount(0);
  await expect(comment).toContainText("Half a thought");
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await expect(page).toHaveURL(new RegExp(`#/b/${board}/i/1$`));
  expect(await storedIs(page, other.token), "Keep editing stores nothing").toBe(false);
  expect(page.url().includes("token=")).toBe(false);
  // Discard goes on: the switch question, then the switch.
  await pasteLink(page, other.token);
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await page.locator('[data-testid="token-switch-confirm"]').click();
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(true);

  // The create form, as the other agent: a title typed asks before a link switches back.
  await page.evaluate((b) => (location.hash = `#/b/${b}`), board);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await page.locator('[data-testid="new-item"]').click();
  const title = page.locator('[data-testid="create-title"]');
  await title.fill("A task not yet created");
  await pasteLink(page, state.token);
  await expect(confirm).toBeVisible();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("the new task");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(confirm).toHaveCount(0);
  await expect(title).toHaveValue("A task not yet created");
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(true);
  await pasteLink(page, state.token);
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(switchDialog(page)).toContainText(state.agent.name);
  await page.locator('[data-testid="token-switch-confirm"]').click();
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, state.token)).toBe(true);
  await expect(page.locator('[data-testid="create-item"]')).toHaveCount(0);
});

test("a malformed token escape is stripped and not valid, on the first load and pasted, and nothing crashes", async ({ page }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.name));
  await authorize(page, state);
  await openAt(page, state.httpUrl, "#token=%E0%A4%A");
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  expect(await tokenInAddress(page, [])).toBe(false);
  await page.keyboard.press("Escape");
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  await page.evaluate(() => (location.hash = "#token=%"));
  await expect(switchDialog(page)).toContainText("isn't valid");
  expect(await tokenInAddress(page, [])).toBe(false);
  await page.keyboard.press("Escape");
  expect(await storedIs(page, state.token)).toBe(true);
  expect(errors).toEqual([]);
});

// PR #80 review run 1. Holds `hello` for `token` (the candidate's) until the returned release is called.
async function holdHello(page: Page, token: string): Promise<() => void> {
  let release: () => void = () => undefined;
  const released = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/api/v1/hello", async (route) => {
    if (route.request().headers().authorization === `Bearer ${token}`) await released;
    await route.fallback();
  });
  return release;
}

test("a newer adoption voids an older pending link: its late hello reopens nothing, and a 401 on the new session never adopts it", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "stale-candidate");
  const other = await newAgent(state, "stale-other", "human");
  await openBoard(page, state, board);
  const release = await holdHello(page, other.token);
  // The other agent's link is asked about (its hello goes out), and its move is
  // undone back to the board, before the tab's own link comes: a link pasted
  // while that undo is in flight is a different case (on a
  // slow runner the own link came first and the tab stayed on the board).
  const asked = page.waitForRequest((r) => isHello(r.url()) && r.headers().authorization === `Bearer ${other.token}`);
  await pasteLink(page, other.token);
  await asked;
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
  // The tab's own link arrives next: adopted (the same token), the older candidate void.
  await pasteLink(page, state.token);
  await expect(page.locator(`a.board-item[data-slug="${board}"]`)).toBeVisible();
  // Its late hello is answered and handled, and reopens nothing.
  const answered = page.waitForResponse((r) => isHello(r.url()) && r.request().headers().authorization === `Bearer ${other.token}`);
  release();
  await (await answered).finished();
  await settle(page);
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  // The session is rejected from now on: the stale candidate must not be
  // adopted. An adoption would start its session, so no hello with its token
  // may go out after this point.
  let candidateHellos = 0;
  page.on("request", (r) => {
    if (isHello(r.url()) && r.headers().authorization === `Bearer ${other.token}`) candidateHellos += 1;
  });
  await page.route("**/api/v1/**", async (route) => {
    if (route.request().headers().authorization === `Bearer ${state.token}`) {
      await route.fulfill({ status: 401, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unauthorized", message: "unauthorized", retryable: false } }) });
    } else await route.fallback();
  });
  await page.evaluate(() => (location.hash = "#/unified"));
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await settle(page);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  expect(candidateHellos, "no session was started with the stale candidate").toBe(0);
  expect(await storedIs(page, other.token), "the stale candidate was never stored").toBe(false);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveCount(0);
});

test("confirming a switch checks unsaved changes made while the link was being checked: Keep editing keeps the identity and the draft", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "late-draft");
  const other = await newAgent(state, "late-draft-b", "human");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  const release = await holdHello(page, other.token);
  await pasteLink(page, other.token);
  // Nothing unsaved when the link arrived; a draft is typed while its hello is pending.
  await page.locator('[data-testid="general-name"]').fill("Typed while checking");
  release();
  await expect(switchDialog(page)).toBeVisible();
  await page.locator('[data-testid="token-switch-confirm"]').click();
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("General");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(page.locator('[data-testid="confirm"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="general-name"]')).toHaveValue("Typed while checking");
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, other.token), "the token was never stored").toBe(false);
  expect(await storedIs(page, state.token)).toBe(true);
  expect(page.url().includes("token=")).toBe(false);
});

// Mirrors the page's own edit counting: input, change and click inside the current settings section.
const mirror = (page: Page): Promise<number> => page.evaluate(() => {
  const w = window as unknown as { e2eCounts: WeakMap<Element, number> };
  const el = document.querySelector('[data-testid="board-settings"]');
  return el === null ? -1 : (w.e2eCounts.get(el) ?? 0);
});

// Review run 2 on PR #80: a Discard consent is an edit count. One for the
// tab (never restarting) keeps a settings page opened later, whose new draft
// reaches the same number, from passing as consent.
test("a Discard consent from an earlier settings page does not cover a new draft with the same edit count", async ({ page }) => {
  await page.addInitScript(() => {
    const counts = new WeakMap<Element, number>();
    (window as unknown as { e2eCounts: WeakMap<Element, number> }).e2eCounts = counts;
    for (const type of ["input", "change", "click"]) {
      document.addEventListener(type, (e) => {
        const el = e.target instanceof Element ? e.target.closest('[data-testid="board-settings"]') : null;
        if (el !== null) counts.set(el, (counts.get(el) ?? 0) + 1);
      }, true);
    }
  });
  const state = readState();
  const board = await createBoard(state, "remount-consent");
  const other = await newAgent(state, "remount-b", "human");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}/settings`);
  const settings = page.locator('[data-testid="board-settings"]');
  await expect(settings).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await page.locator('[data-testid="general-name"]').fill("First draft");

  // The link arrives over the draft: Discard gives consent, at count C.
  const release = await holdHello(page, other.token);
  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(page.locator('[data-testid="confirm"]')).toHaveCount(0);
  const consent = await mirror(page);
  expect(consent).toBeGreaterThan(0);

  // Leave settings (Discard again), come back: a new page whose count restarts.
  await page.evaluate((b) => (location.hash = `#/b/${b}`), board);
  if (await page.locator('[data-testid="confirm"]').isVisible().catch(() => false)) await page.locator('[data-testid="confirm-ok"]').click();
  await expect(settings).toHaveCount(0);
  await page.evaluate((b) => (location.hash = `#/b/${b}/settings`), board);
  await expect(settings).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  const name = page.locator('[data-testid="general-name"]');
  await name.focus();
  // A new draft, typed until its count equals the old consent.
  // (Focus leaving the field adds its `change`, the last edit before Confirm.)
  while ((await mirror(page)) < consent - 1) await page.keyboard.press("x");
  const draft = await name.inputValue();

  release();
  await expect(switchDialog(page)).toBeVisible();
  await name.blur();
  expect(await mirror(page)).toBe(consent);
  await page.locator('[data-testid="token-switch-confirm"]').click();
  // The new draft must be asked about; Keep editing keeps it and the identity.
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(name).toHaveValue(draft);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(false);
});

const topmostIsSwitch = (page: Page): Promise<boolean> =>
  page.evaluate(() => {
    const box = document.querySelector('[data-testid="token-switch-stay"]')?.getBoundingClientRect();
    if (!box) return false;
    const hit = document.elementFromPoint(box.left + box.width / 2, box.top + box.height / 2);
    return hit?.closest('[data-testid="token-switch"]') !== null && hit !== null;
  });
// Review run 3 on PR #80: the question opened over an attachment preview is
// drawn on top and takes the keys first: focus in it, Tab kept in it, and
// Escape answers it (Stay) while the preview stays open.
for (const start of ["tab", "report", "guest"]) test(`the switch question over an open attachment preview is on top and owns Escape and Tab (${start})`, async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "over-preview");
  const other = await newAgent(state, "over-preview-b", "human");
  await createTask(state, board, "Plan");
  await upload(state, { item: `${board}#1`, name: "plan.html", type: "text/html" }, Buffer.from("<!doctype html><button>Plan</button>"));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await page.locator('[data-testid="attachment-open"]').click();
  const preview = page.locator('[data-testid="attachment-preview"]');
  await expect(preview).toBeVisible();
  await expect(preview.getByRole("button", { name: "Check for HTML" }), "HTML report requires an explicit check").toHaveCount(1);
  await preview.getByRole("button", { name: "Check for HTML" }).click();
  await expect(preview.getByTestId("report")).toHaveAttribute("data-state", "loaded");
  const tab = preview.getByRole("tab", { selected: true });
  const opener = start === "guest"
    ? preview.frameLocator("iframe").frameLocator("iframe").getByRole("button", { name: "Plan" })
    : start === "report" ? preview.getByRole("button", { name: "Source", exact: true }) : tab;
  const target = start === "guest" ? preview.locator("iframe") : opener;
  await opener.focus();
  await expect(opener).toBeFocused();
  await expect(target).toBeFocused();
  const address = page.url();

  await page.evaluate((v) => (location.hash = `#token=${encodeURIComponent(v)}`), other.token);
  await expect(switchDialog(page)).toBeVisible();
  expect(await topmostIsSwitch(page), "the question is drawn above the preview").toBe(true);
  const stay = page.getByTestId("token-switch-stay");
  const confirm = page.getByTestId("token-switch-confirm");
  await expect(stay).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(confirm).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(stay).toBeFocused();
  await page.keyboard.press("Shift+Tab");
  await expect(confirm).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(preview, "Escape answered the question, not the preview").toBeVisible();
  expect(page.url() === address).toBe(true);
  await expect(tab).toHaveText("plan.html");
  await expect(target).toBeFocused();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(false);
  // The next Escape closes the preview.
  if (start !== "tab") await tab.focus();
  await page.keyboard.press("Escape");
  await expect(preview).toHaveCount(0);
});

// Gate on PR #80: only a person confirms. A click from page script is not
// trusted, and a held key's repeat is not a decision; both are ignored, and a
// real click still switches.
test("Confirm answers only a person: a script's click and a held key's repeat don't switch", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "trusted-confirm");
  const other = await newAgent(state, "trusted-b", "human");
  await openBoard(page, state, board);
  // Enter is already held when the question appears.
  await page.keyboard.down("Enter");
  await pasteLink(page, other.token);
  await expect(switchDialog(page)).toBeVisible();
  const confirm = page.locator('[data-testid="token-switch-confirm"]');
  // Armed first: each check below then rests on its own guard alone, not on
  // the arming delay (PR #93 gate).
  await expect(confirm).toHaveAttribute("data-armed", "true");
  await page.evaluate(() => (document.querySelector('[data-testid="token-switch-confirm"]') as HTMLElement).click());
  await settled(page);
  await expect(switchDialog(page), "a script's click did not confirm").toBeVisible();
  // What reaches Confirm now is the held key's repeat.
  await confirm.focus();
  await expect(confirm).toHaveAttribute("data-armed", "true");
  await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await settled(page);
  await expect(switchDialog(page), "a repeat did not confirm").toBeVisible();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, state.token)).toBe(true);
  expect(await storedIs(page, other.token)).toBe(false);
  await confirm.click();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(true);
});

// Gate on PR #80, Opus 4: `board web` issues links for human agents only, so
// a link whose token signs in as any other agent isn't valid (OK only, nothing
// adopted). A human's link names the agent and its kind, as the header does.
test("a link for a non-human agent isn't valid; a human agent's link names its kind", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "link-kind");
  const bot = await newAgent(state, "link-kind-bot", "agent");
  const human = await newAgent(state, "link-kind-human", "human", "Kind Human");
  await openBoard(page, state, board);
  await pasteLink(page, bot.token);
  await expect(switchDialog(page)).toContainText("isn't valid");
  await expect(page.locator('[data-testid="token-switch-confirm"]')).toHaveCount(0);
  await page.locator('[data-testid="token-switch-stay"]').click();
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, bot.token)).toBe(false);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));

  await pasteLink(page, human.token);
  await expect(switchDialog(page)).toContainText("Kind Human");
  await expect(switchDialog(page)).toContainText(`@${human.agent.name}`);
  await expect(page.locator('[data-testid="token-switch-kind"]')).toHaveText("human");
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, human.token)).toBe(false);
});

// Gate on PR #80, Opus 5: Stay is the default and the primary button, and
// Confirm ignores activation for a moment after the question appears, so a
// click already on its way when it opened doesn't switch. The page's clock is
// held still from before the question appears, so the first click is
// certainly inside that moment.
test("Confirm is armed only after a moment: a trusted click as the question appears does nothing, one after switches", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "armed-confirm");
  const other = await newAgent(state, "armed-b", "human");
  await page.clock.install();
  await openBoard(page, state, board);
  const release = await holdHello(page, other.token);
  await pasteLink(page, other.token);
  await page.clock.pauseAt((await page.evaluate(() => Date.now())) + 1_000);
  release();
  await expect(switchDialog(page)).toBeVisible();
  await expect(page.locator('[data-testid="token-switch-stay"]')).toHaveClass(/\bprimary\b/);
  const confirm = page.locator('[data-testid="token-switch-confirm"]');
  await expect(confirm).not.toHaveClass(/\bprimary\b/);
  await expect(confirm).toHaveAttribute("data-armed", "false");
  await confirm.click({ force: true });
  await expect(switchDialog(page), "a click as it appeared did not confirm").toBeVisible();
  expect(await storedIs(page, other.token)).toBe(false);
  await page.clock.runFor(500);
  await expect(confirm).toHaveAttribute("data-armed", "true");
  await confirm.click();
  await page.clock.resume();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${other.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(true);
});

// Gate on PR #80, Opus 6a: a rotated token recovers. The first load's stored
// token is rejected, and the link that came with it is adopted without asking
// (no identity of the tab's was ever confirmed); only the new token is stored.
test("a first load with a stale stored token and a fresh link adopts the link silently and stores only it", async ({ page }) => {
  const state = readState();
  const fresh = await newAgent(state, "stale-fresh", "human");
  await page.context().addInitScript(() => {
    try {
      if (!localStorage.getItem("board.token")) localStorage.setItem("board.token", "e2e-stale-token");
    } catch {
      // No storage: nothing stale either.
    }
  });
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(fresh.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${fresh.agent.name} `), { timeout: 15_000 });
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await tokenInAddress(page, [fresh.token])).toBe(false);
  const storage = await page.evaluate((token) => {
    const values = Object.keys(localStorage).map((key) => localStorage.getItem(key));
    return { fresh: localStorage.getItem("board.token") === token, stale: values.includes("e2e-stale-token") };
  }, fresh.token);
  expect(storage.fresh, "the link's token is stored").toBe(true);
  expect(storage.stale, "the stale token is gone").toBe(false);
});

// Gate on PR #80, Opus 6b: the tab's session rejected while the question is
// open drops the pending link: the question closes, and nothing is stored or
// adopted.
test("a 401 while the switch question is open closes it, and nothing is stored", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "dialog-401");
  const other = await newAgent(state, "dialog-401-b", "human");
  await openBoard(page, state, board);
  await pasteLink(page, other.token);
  await expect(switchDialog(page)).toBeVisible();
  // A hello with the pasted token from here on would be an adoption starting (the question's own hello is already in).
  let adoptions = 0;
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/api/v1/hello" && request.headers().authorization === `Bearer ${other.token}`) adoptions += 1;
  });
  await page.route("**/api/v1/**", async (route) => {
    if (route.request().headers().authorization === `Bearer ${state.token}`) {
      await route.fulfill({ status: 401, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unauthorized", message: "unauthorized", retryable: false } }) });
    } else await route.fallback();
  });
  await page.evaluate(() => (location.hash = "#/unified"));
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await expect(switchDialog(page)).toHaveCount(0);
  await settled(page);
  expect(adoptions, "no sign-in started for the pasted token").toBe(0);
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveCount(0);
  const stored = await page.evaluate((token) => ({ any: localStorage.getItem("board.token") !== null, pasted: localStorage.getItem("board.token") === token }), other.token);
  expect(stored.pasted, "the pasted token was not stored").toBe(false);
  expect(stored.any, "the rejected token was forgotten and nothing replaced it").toBe(false);
  await page.reload();
  await expect(page.getByTestId("unauthorized")).toBeVisible();
  await expect(page.getByTestId("signed-in")).toHaveCount(0);
});

// The listener's origin with nothing stored. A link adopted without asking must sign in as a human agent, as
// `board web` issues: the new session's own hello says so before any view
// mounts, and anything else is rolled back. Nothing stays stored, the tab is
// signed out, and it says the link isn't valid; no view ever runs as that
// agent.
test("a non-human agent's link that would be adopted without asking is rolled back: nothing stays stored, and it isn't valid", async ({ page }) => {
  const state = readState();
  const bot = await newAgent(state, "silent-bot", "agent");
  let botCalls = 0;
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/api/v1/rpc" && request.headers().authorization === `Bearer ${bot.token}`) botCalls += 1;
  });
  const anythingStored = (): Promise<boolean> => page.evaluate(() => localStorage.getItem("board.token") !== null);
  // A fresh context: nothing stored, so the link is adopted without asking, then checked.
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(bot.token)}`);
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  await expect(page.locator('[data-testid="token-switch-confirm"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveCount(0);
  expect(await anythingStored(), "nothing stays stored").toBe(false);
  expect(await tokenInAddress(page, [bot.token])).toBe(false);
  await page.locator('[data-testid="token-switch-stay"]').click();
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  // Pasted into the signed-out tab: the same.
  await pasteLink(page, bot.token);
  await expect(switchDialog(page)).toContainText("isn't valid");
  expect(await anythingStored()).toBe(false);
  await page.keyboard.press("Escape");
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  expect(botCalls, "no view ran as the non-human agent").toBe(0);
});

// The questions are a lazy chunk. While it is held or its
// fetch fails, nothing is asked, adopted or stored; Retry then asks, and
// Stay still keeps the identity.
test("while the questions' chunk loads or fails, nothing is adopted or stored; Retry then asks", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "prompts-chunk");
  const other = await newAgent(state, "prompts-chunk-b", "human");
  await openBoard(page, state, board);
  let fail = true;
  let held = true;
  let release: () => void = () => undefined;
  const released = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/assets/prompts-*.js", async (route) => {
    if (held) await released;
    if (fail) await route.abort();
    else await route.fallback();
  });
  const signedIn = page.locator('[data-testid="signed-in"]');
  // The link's own sign-in check answers while the chunk is held.
  const answered = page.waitForResponse((response) => new URL(response.url()).pathname === "/api/v1/hello" && response.request().headers().authorization === `Bearer ${other.token}`);
  await pasteLink(page, other.token);
  await answered;
  await settled(page);
  await expect(switchDialog(page), "nothing is asked while the chunk loads").toHaveCount(0);
  expect(await storedIs(page, other.token), "nothing adopted while the chunk loads").toBe(false);
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  held = false;
  release();
  const retry = page.locator('.prompt-host [data-testid="lazy-retry"]');
  await expect(retry).toBeVisible();
  await expect(switchDialog(page)).toHaveCount(0);
  expect(await storedIs(page, other.token), "nothing adopted when the chunk failed").toBe(false);
  expect(await storedIs(page, state.token)).toBe(true);
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(page.url().includes("token=")).toBe(false);
  fail = false;
  await retry.click();
  await expect(switchDialog(page)).toContainText(other.agent.name);
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('.prompt-host [data-testid="lazy-error"]')).toHaveCount(0);
  expect(await storedIs(page, other.token)).toBe(false);
  await expect(signedIn).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
});

test("a sign-in link offers a retry after the preview request fails", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "preview-retry");
  const other = await newAgent(state, "preview-retry-human", "human");
  await openBoard(page, state, board);
  let status = 503;
  await page.route("**/api/v1/hello", (route) =>
    route.request().headers().authorization === `Bearer ${other.token}` && status
      ? route.fulfill({ status }) : route.fallback());
  const dialog = switchDialog(page);
  const retry = dialog.getByRole("button", { name: "Try again" });
  await pasteLink(page, other.token);
  await expect(dialog.getByRole("heading")).toHaveText("Could not check this link");
  expect(await storedIs(page, state.token)).toBe(true);
  expect(page.url().includes("token=")).toBe(false);
  status = 401;
  await retry.click();
  await expect(dialog.getByRole("heading")).toHaveText("This sign-in link isn't valid");
  await expect(retry).toHaveCount(0);
  await page.keyboard.press("Escape");
  status = 503;
  await pasteLink(page, other.token);
  await expect(retry).toBeVisible();
  status = 0;
  await retry.click();
  await expect(dialog.getByRole("heading")).toContainText(other.agent.name);
  expect(await storedIs(page, state.token)).toBe(true);
});

test("a sign-in link offers a retry after the preview script fails to load", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "preview-script");
  const other = await newAgent(state, "preview-script-human", "human");
  await openBoard(page, state, board);
  let fail = true;
  await page.route("**/assets/SignInHelp-*.js", (route) => fail ? route.abort() : route.fallback());
  await pasteLink(page, other.token);
  const dialog = switchDialog(page);
  await expect(dialog.getByRole("heading")).toHaveText("Could not check this link");
  fail = false;
  await dialog.getByRole("button", { name: "Try again" }).click();
  await expect(dialog.getByRole("heading")).toContainText(other.agent.name);
  expect(await storedIs(page, state.token)).toBe(true);
});

// PR #93 review run 1: a link adopted without asking is stored only once its
// session's hello names a human, and while that hello fails some other way
// (the daemon unreachable) no view loads, so nothing but hello is ever sent
// with the unvetted token.
test("a link adopted without asking is stored only after its hello names a human; nothing else uses it before", async ({ page }) => {
  const state = readState();
  const human = await newAgent(state, "vet-human", "human");
  const used: string[] = [];
  page.on("request", (request) => {
    if (request.headers().authorization === `Bearer ${human.token}`) used.push(new URL(request.url()).pathname);
  });
  let failing = true;
  let failedHellos = 0;
  await page.route("**/api/v1/hello", async (route) => {
    if (failing && route.request().headers().authorization === `Bearer ${human.token}`) {
      failedHellos += 1;
      await route.fulfill({ status: 503, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "unavailable", message: "unavailable", retryable: true } }) });
    } else await route.fallback();
  });
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(human.token)}`);
  // The first failure was handled in full when the session asks again (its own retry delay is 1 s).
  await expect.poll(() => failedHellos, { timeout: 15_000 }).toBeGreaterThanOrEqual(2);
  await settled(page);
  expect(await page.evaluate(() => localStorage.getItem("board.token") === null), "nothing stored while unvetted").toBe(true);
  expect(used.length > 0 && used.every((path) => path === "/api/v1/hello"), "only hello carried the unvetted token").toBe(true);
  await expect(page.locator("main.picker")).toHaveCount(0);
  failing = false;
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${human.agent.name} `), { timeout: 40_000 });
  expect(await storedIs(page, human.token), "stored once vetted").toBe(true);
});

// PR #93 review run 1: when the switch question opens over the unsaved-changes
// prompt, the keys are its own: Escape stays (it closes) and the prompt under
// it stays open.
test("the switch question opened over the unsaved-changes prompt takes Escape and Tab; the prompt stays", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "stacked");
  const other = await newAgent(state, "stacked-b", "human");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}/#/b/${board}/settings`);
  await expect(page.locator('[data-testid="board-settings"]')).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  const release = await holdHello(page, other.token);
  await pasteLink(page, other.token);
  await page.locator('[data-testid="general-name"]').fill("A draft");
  await page.evaluate((b) => (location.hash = `#/b/${b}`), board);
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  release();
  await expect(switchDialog(page)).toBeVisible();
  await page.keyboard.press("Tab");
  expect(await page.evaluate(() => document.activeElement?.closest('[data-testid="token-switch"]') != null), "Tab stays in the switch question").toBe(true);
  await page.keyboard.press("Escape");
  await expect(switchDialog(page)).toHaveCount(0);
  await expect(page.locator('[data-testid="confirm"]'), "the unsaved prompt is still open").toBeVisible();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
});

// PR #93 review run 2: the vetted token is stored compare-and-set, so a token
// another tab stored while this tab's hello was pending is never overwritten.
test("a vetted link token never overwrites a token another tab stored while it was pending", async ({ page, context }) => {
  const state = readState();
  const human = await newAgent(state, "cas-human", "human");
  const release = await holdHello(page, human.token);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(human.token)}`);
  // Another tab of this origin stores its own token meanwhile.
  const second = await context.newPage();
  await second.goto(state.httpUrl);
  await second.evaluate((t) => localStorage.setItem("board.token", t), state.token);
  release();
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${human.agent.name} `), { timeout: 15_000 });
  await settled(page);
  expect(await storedIs(page, state.token), "the other tab's token stays stored").toBe(true);
  expect(await storedIs(page, human.token), "the vetted token did not overwrite it").toBe(false);
  await second.close();
});

test("a link with the stored token writes nothing, so it never puts that token back over one another tab stores meanwhile", async ({ page, context }) => {
  const state = readState();
  const other = await newAgent(state, "lock-human", "human");
  await authorize(page, state);
  // Each tab records the changes of the stored token that the other tab makes, as labels only.
  await context.addInitScript(([mine, theirs]) => {
    const label = (v: string | null): string => (v === mine ? "stored token" : v === theirs ? "other token" : v === null ? "nothing" : "another token");
    const seen: string[] = [];
    (window as unknown as { tokenChanges: string[] }).tokenChanges = seen;
    window.addEventListener("storage", (e) => {
      if (e.key === "board.token" || e.key === null) seen.push(`${label(e.oldValue)} to ${label(e.newValue)}`);
    });
  }, [state.token, other.token]);
  // Another tab of this origin holds the token lock (its own write in progress).
  const second = await context.newPage();
  await second.goto(state.httpUrl);
  await second.evaluate(
    () =>
      new Promise<void>((granted) => {
        void navigator.locks.request("board.token", () => {
          granted();
          return new Promise<void>((done) => {
            (window as unknown as { releaseTokenLock: () => void }).releaseTokenLock = done;
          });
        });
      }),
  );
  // This tab opens a link with the token that storage holds: adopted without asking.
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(state.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  // The other tab stores its token and lets the lock go.
  await second.evaluate((t) => {
    localStorage.setItem("board.token", t);
    (window as unknown as { releaseTokenLock: () => void }).releaseTokenLock();
  }, other.token);
  // The queued write of this tab has run when no token lock is held or pending: what storage holds then is final.
  await lockQueueIdle(page);
  const held = await page.evaluate(([mine, theirs]) => { const v = localStorage.getItem("board.token"); return v === mine ? "stored token" : v === theirs ? "other token" : v === null ? "nothing" : "another token"; }, [state.token, other.token]);
  const changes = (p: Page): Promise<string> => p.evaluate(() => (window as unknown as { tokenChanges?: string[] }).tokenChanges?.join(", ") || "none");
  expect(held, `storage holds the other tab's token (changes this tab saw: ${await changes(page)}; changes the second tab saw: ${await changes(second)})`).toBe("other token");
  await second.close();
});

// PR #93 gate, item 1: a page whose path starts with `//` (`http://<listener>//other.example/`)
// still loses its token: a history write with that path alone reads as another origin and throws.
test("a link opened at a path that starts with // loses its token, and the tab starts", async ({ page }) => {
  const state = readState();
  await page.goto(`${state.httpUrl}//other.example/#token=${encodeURIComponent(state.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `), { timeout: 15_000 });
  expect(await tokenInAddress(page, [state.token]), "the token left the address").toBe(false);
  expect(new URL(page.url()).pathname, "the page stays where it was opened").toBe("//other.example/");
  expect(await storedIs(page, state.token)).toBe(true);
});

// PR #93 gate, item 3: a build before PR #93 could store any agent's token. A link with that
// stored token is vetted too.
test("a non-human agent's token stored by an older build is vetted when a link carries it", async ({ page }) => {
  const state = readState();
  const bot = await newAgent(state, "stored-bot", "agent");
  // Storage holds the bot's token whenever it is empty, as an older build left it.
  await authorize(page, state, bot);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(bot.token)}`);
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  await expect(page.locator('[data-testid="signed-in"]')).toHaveCount(0);
  expect(await storedIs(page, bot.token), "the first load forgot it").toBe(false);
  await page.locator('[data-testid="token-switch-stay"]').click();
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
});

/** Counts the board data requests made with `token` (any API call but its session's hello): a view running as its agent makes them. */
function countCalls(page: Page, token: string): () => number {
  let calls = 0;
  page.on("request", (request) => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith("/api/v1/") && path !== "/api/v1/hello" && request.headers().authorization === `Bearer ${token}`) calls += 1;
  });
  return () => calls;
}

// PR #93 gate re-check, item 3: every session start is checked, from any source. A non-human
// agent's stored token under a human's link never runs a view, and the human's link signs in.
test("a stored non-human agent's token under a human's link never runs, and the human's link signs in", async ({ page }) => {
  const state = readState();
  const bot = await newAgent(state, "stored-bot-a", "agent");
  const human = await newAgent(state, "link-human-b", "human");
  const botCalls = countCalls(page, bot.token);
  await authorize(page, state, bot);
  await openAt(page, state.httpUrl, `#token=${encodeURIComponent(human.token)}`);
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${human.agent.name} `), { timeout: 15_000 });
  await settled(page);
  expect(await storedIs(page, human.token), "the human's token is stored").toBe(true);
  expect(await tokenInAddress(page, [bot.token, human.token])).toBe(false);
  expect(botCalls(), "no view ran as the non-human agent").toBe(0);
});

// PR #93 gate re-check, item 3: a reload with a non-human agent's stored token (no link) is not
// valid either: signed out with the notice, the token forgotten, no view run.
test("a reload with a non-human agent's stored token is not valid: signed out, forgotten, no view ran", async ({ page }) => {
  const state = readState();
  const bot = await newAgent(state, "reload-bot", "agent");
  const botCalls = countCalls(page, bot.token);
  await page.goto(state.httpUrl);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await page.evaluate((t) => localStorage.setItem("board.token", t), bot.token);
  await page.reload();
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  await expect(page.locator('[data-testid="signed-in"]')).toHaveCount(0);
  expect(await storedIs(page, bot.token), "the reload forgot it").toBe(false);
  await page.locator('[data-testid="token-switch-stay"]').click();
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  expect(botCalls(), "no view ran as the non-human agent").toBe(0);
});

// PR #93 gate, item 4: an open task moved to another board while a comment is typed asks once,
// and the tab never bounces between entries; Discard shows the task in place of this entry.
test("a task moved to another board under a comment draft asks once and never bounces; Discard follows it in place", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "reloc-from");
  const target = await createBoard(state, "reloc-to");
  const created = await createTask(state, board, "Moving");
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await page.evaluate(([b, n]) => (location.hash = `#/b/${b}/i/${n}`), [board, String(created.item.number)]);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="comment-text"]').fill("Half a thought");
  const before = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash, length: history.length }));
  await page.evaluate(() => {
    const w = window as unknown as { moves: number; calls: Record<string, number> };
    w.moves = 0;
    w.calls = { go: 0, pushState: 0, replaceState: 0, hashchange: 0 };
    addEventListener("popstate", () => (w.moves += 1));
    addEventListener("hashchange", () => (w.calls.hashchange += 1));
    for (const name of ["go", "pushState", "replaceState"] as const) {
      const original = history[name].bind(history) as (...args: unknown[]) => unknown;
      (history as unknown as Record<string, unknown>)[name] = (...args: unknown[]) => {
        w.calls[name] += 1;
        return original(...args);
      };
    }
  });
  await rpc(state, "move_item_board", { item: `${board}#${created.item.number}`, to_board: target });
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("a comment");
  await settled(page);
  const during = await page.evaluate(() => ({ moves: (window as unknown as { moves: number }).moves, i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  expect(during, "no traversal while it asks").toEqual({ moves: 0, i: before.i, hash: before.hash });
  const calls = await page.evaluate(() => (window as unknown as { calls: Record<string, number> }).calls);
  expect(calls, "no history call and no hash change while it asks").toEqual({ go: 0, pushState: 0, replaceState: 0, hashchange: 0 });
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(page).toHaveURL(new RegExp(`#/b/${target}/i/\\d+$`));
  const after = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, length: history.length }));
  expect(after, "the same entry, no new one").toEqual({ i: before.i, length: before.length });
});

// PR #93 gate, item 5: a move refused while the undo of an earlier refused move is still in
// flight issues no second `history.go`: the tab ends on the entry it shows.
test("a move refused while an earlier undo is in flight ends on the entry shown, with no overshoot", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "undo-serial");
  const created = await createTask(state, board, "Plan");
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await page.evaluate(([b, n]) => (location.hash = `#/b/${b}/i/${n}`), [board, String(created.item.number)]);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="comment-text"]').fill("Half a thought");
  const before = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  // A slow traversal (they are asynchronous): the first undo's `history.go` is held until a
  // second move has arrived and been refused. That one must wait for the first undo's landing,
  // never issue a second `history.go` meanwhile (whose distance, from the entry shown, applies
  // after the first and overshoots to an entry before the one shown).
  await page.evaluate(() => {
    const w = window as unknown as { early: number; lowest: number; goCalls: number; released: boolean };
    w.early = 0;
    w.lowest = Number.POSITIVE_INFINITY;
    w.goCalls = 0;
    w.released = false;
    addEventListener("popstate", () => {
      const i = (history.state as { i?: unknown } | null)?.i;
      if (typeof i === "number") w.lowest = Math.min(w.lowest, i);
    });
    const go = history.go.bind(history);
    let held: "first" | "holding" | "released" = "first";
    history.go = (delta?: number) => {
      w.goCalls += 1;
      if (held === "released") return go(delta);
      if (held === "holding") {
        w.early += 1;
        return go(delta);
      }
      held = "holding";
      setTimeout(() => {
        location.hash = "#/unified";
        setTimeout(() => {
          held = "released";
          w.released = true;
          go(delta);
        }, 200);
      }, 0);
    };
    location.hash = "#/b/nowhere";
  });
  // The undo landed on the entry shown, after the scripted release: nothing follows a landing there.
  // Two `history.go` calls in all: the held undo, and the one correction that the landing (App's `onPop`) makes
  // when the held undo arrives on the entry before the target. A missing correction or a late one fails the count.
  await expect
    .poll(() => page.evaluate(() => ((window as unknown as { released: boolean }).released ? { i: (history.state as { i?: number } | null)?.i, hash: location.hash } : null)), { timeout: 15_000 })
    .toEqual(before);
  await settled(page);
  const after = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  const seen = await page.evaluate(() => ({ early: (window as unknown as { early: number }).early, lowest: (window as unknown as { lowest: number }).lowest, goCalls: (window as unknown as { goCalls: number }).goCalls }));
  expect(seen, "no second undo while the first is in flight, no entry before the one shown, the one correction, and no late undo").toEqual({ early: 0, lowest: before.i, goCalls: 2 });
  expect(after, "back on the entry shown").toEqual(before);
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await expect(panel.locator('[data-testid="comment-text"]')).toContainText("Half a thought");
});

// PR #93 gate, item 6: the structured answer form's kept answers make a reload warn, also after
// the form closes; the link form and the pull-request input ask before a switch drops them.
test("kept structured answers warn on a reload; the link form and the pull-request input are drafts", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "more-drafts");
  const asker = await newAgent(state, "more-drafts-asker");
  await joinBoard(state, board, asker);
  const created = await createTask(state, board, "Answer me");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "One question", questions: [{ id: "notes", header: "Notes", question: "Anything else?" }] }, asker);
  const other = await newAgent(state, "more-drafts-b", "human");
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  const unloadWarns = (): Promise<boolean> =>
    page.evaluate(() => {
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      return event.defaultPrevented;
    });
  const form = panel.locator('[data-testid="waiting-questions-form"]');
  await expect(form.locator('[data-testid="question"]')).toHaveCount(1);
  expect(await unloadWarns(), "nothing typed yet").toBe(false);
  await form.locator('[data-testid="question-freeform-text"]').fill("Tag it v2.");
  expect(await unloadWarns(), "the answer typed").toBe(true);
  // The form closes (the board, no item open): the kept answer still warns.
  await page.evaluate((b) => (location.hash = `#/b/${b}`), board);
  await expect(panel).toHaveCount(0);
  expect(await unloadWarns(), "the kept answer after its form closed").toBe(true);

  // The link form: a target typed asks before a link switches identity.
  await page.evaluate(([b, n]) => (location.hash = `#/b/${b}/i/${n}`), [board, String(created.item.number)]);
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await pickItemAction(page, "action-links");
  await panel.locator('[data-testid="link-target"]').fill("https://example.com/spec");
  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("a link");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(panel.locator('[data-testid="link-target"]')).toHaveValue("https://example.com/spec");
  await panel.locator('[data-testid="link-target"]').fill("");
  // The pull-request input (behind "Add PR"): the same.
  await pickItemAction(page, "action-prs");
  await panel.locator('[data-testid="pr-input"]').fill("acme/api#12");
  await pasteLink(page, other.token);
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("a pull request");
  await page.locator('[data-testid="confirm-cancel"]').click();
  await expect(panel.locator('[data-testid="pr-input"]')).toHaveValue("acme/api#12");
  await expect(page.locator('[data-testid="signed-in"]')).toHaveAttribute("title", new RegExp(`Signed in as ${state.agent.name} `));
  expect(await storedIs(page, other.token)).toBe(false);
});

// PR #93 gate re-check, item 5: Discard chosen while the undo of the refused Back is still in
// flight waits for that undo to land, then redoes the Back from there: never a second
// `history.go` beside the first (which here would leave the app for the entry before it).
test("Discard before the undo of a refused Back lands waits for it, then goes back once", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "discard-early");
  const created = await createTask(state, board, "Plan");
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  const start = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  await page.evaluate(([b, n]) => (location.hash = `#/b/${b}/i/${n}`), [board, String(created.item.number)]);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="comment-text"]').fill("Half a thought");
  // The undo's `history.go` is held until the test lets it go (a slow traversal).
  await page.evaluate(() => {
    const w = window as unknown as { early: number; release: () => void };
    w.early = 0;
    const go = history.go.bind(history);
    let held: number | null = null;
    let state: "first" | "holding" | "released" = "first";
    w.release = () => {
      state = "released";
      go(held ?? 0);
    };
    history.go = (delta?: number) => {
      if (state === "released") return go(delta);
      if (state === "holding") {
        w.early += 1;
        return go(delta);
      }
      state = "holding";
      held = delta ?? 0;
    };
  });
  await page.evaluate(() => history.back());
  await expect(page.locator('[data-testid="confirm"]')).toBeVisible();
  await page.locator('[data-testid="confirm-ok"]').click();
  await settled(page);
  expect(await page.evaluate(() => (window as unknown as { early: number }).early), "Discard waited for the undo").toBe(0);
  await page.evaluate(() => (window as unknown as { release: () => void }).release());
  await expect(page).toHaveURL(new RegExp(`#/b/${board}$`));
  await expect(panel).toHaveCount(0);
  const after = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  expect(after, "back once, on the board").toEqual(start);
});

// PR #93 gate re-check 2, item 3: no view mounts and no board data request goes out until a hello
// has answered and named a human agent. A stored bot token whose first hello fails shows the
// reconnecting screen with no views; once hello answers, it ends not valid.
test("a stored non-human agent's token whose first hello fails mounts no view, and ends not valid once hello answers", async ({ page }) => {
  const state = readState();
  const bot = await newAgent(state, "retry-bot", "agent");
  const botCalls = countCalls(page, bot.token);
  let failed = false;
  await page.route("**/api/v1/hello", async (route) => {
    if (!failed && route.request().headers().authorization === `Bearer ${bot.token}`) {
      failed = true;
      await route.abort();
    } else await route.fallback();
  });
  await page.goto(state.httpUrl);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await page.evaluate((t) => localStorage.setItem("board.token", t), bot.token);
  await page.reload();
  await expect(page.locator('[data-testid="connecting"]')).toHaveAttribute("data-state", "reconnecting");
  await expect(page.locator("main.board, [data-testid='board-picker'], [data-testid='signed-in']")).toHaveCount(0);
  await expect(switchDialog(page)).toContainText("isn't valid", { timeout: 15_000 });
  expect(failed, "the first hello failed").toBe(true);
  expect(await storedIs(page, bot.token), "forgotten").toBe(false);
  expect(botCalls(), "no view ran and no board data was asked for").toBe(0);
});

// PR #93 gate re-check 2: an edit made after Discard, while the undo it waits for is still in
// flight, asks again before the queued navigation runs: the newer draft is never lost unasked.
test("an edit typed after Discard while the undo is in flight asks again before the queued Back runs", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "discard-then-type");
  const created = await createTask(state, board, "Plan");
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await page.evaluate(([b, n]) => (location.hash = `#/b/${b}/i/${n}`), [board, String(created.item.number)]);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  const comment = panel.locator('[data-testid="comment-text"]');
  await comment.fill("Half a thought");
  const shown = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  await page.evaluate(() => {
    const w = window as unknown as { release: () => void };
    const go = history.go.bind(history);
    let held: number | null = null;
    let state: "first" | "holding" | "released" = "first";
    w.release = () => {
      state = "released";
      go(held ?? 0);
    };
    history.go = (delta?: number) => {
      if (state !== "first") return go(delta);
      state = "holding";
      held = delta ?? 0;
    };
  });
  await page.evaluate(() => history.back());
  const confirm = page.locator('[data-testid="confirm"]');
  await expect(confirm).toBeVisible();
  await page.locator('[data-testid="confirm-ok"]').click();
  await expect(confirm).toHaveCount(0);
  // Typed after the consent, before the undo lands.
  await comment.click();
  await comment.press("End");
  await comment.pressSequentially(" and more");
  await page.evaluate(() => (window as unknown as { release: () => void }).release());
  await expect(confirm, "the prompt asks again").toBeVisible();
  await expect(page.locator('[data-testid="unsaved-sections"]')).toContainText("a comment");
  const after = await page.evaluate(() => ({ i: (history.state as { i?: number } | null)?.i, hash: location.hash }));
  expect(after, "still on the item").toEqual(shown);
  await expect(comment).toContainText("Half a thought and more");
});
