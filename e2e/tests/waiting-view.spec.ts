// The "Waiting on you" view: the header entry's primary
// part opens it; the list shows the waits on the viewer newest first, the
// first one selected and open in the main panel; J, K and the arrows move the
// selection, Enter goes into the panel and Esc back to the list; an answer
// ends the wait, its marked row stays and the next row takes the
// selection, with the list's scroll kept; the entry's chevron
// still opens the quick view.
import { test, expect } from "../backstop";
import type { Page } from "@playwright/test";
import { authorize, boardUrl, createBoard, createProjectItem, createTask, frames, joinBoard, newAgent, readState, rpc } from "../helpers";

test("the Waiting on you view: newest first, keys, answering in the panel, and the quick view", async ({ page }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  // A fresh viewer, so the list holds only this test's waits.
  const viewer = await newAgent(state, "triage-viewer", "human");
  const asker = await newAgent(state, "triage-asker");
  const board = await createBoard(state, "triage");
  await joinBoard(state, board, asker);
  await joinBoard(state, board, viewer);
  const ask = async (title: string, structured: boolean): Promise<string> => {
    const created = await (structured ? createProjectItem : createTask)(state, board, title);
    const ref = `${board}#${created.item.number}`;
    if (structured) await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Other recipient?" }, asker);
    const questions = [{ id: "db", header: "Database", question: "Which one?", options: [{ label: "SQLite" }, { label: "Postgres" }] }];
    await rpc(state, "set_waiting", { item: ref, agent: viewer.agent.name, question: structured ? "One question" : "Is Thursday still the window?", ...(structured ? { questions } : {}) }, asker);
    return ref;
  };
  // Two older waits, so the list still overflows its short window after the answered row leaves.
  await ask("Check the backup", false);
  await ask("Approve the notes", false);
  const oldest = await ask("Confirm the window", false);
  const middle = await ask("Pick the database", true);
  const newest = await ask("Choose the cache", true);
  const number = (ref: string): string => ref.slice(ref.indexOf("#") + 1);
  const waitId = async (ref: string): Promise<string> => (await rpc(state, "get_item", { item: ref })).item.waits.find((wait: { agent: { id: string } }) => wait.agent.id === viewer.agent.id).wait_id;
  const answerWait = await waitId(middle);

  // A short window, so the list scrolls.
  await page.setViewportSize({ width: 1280, height: 330 });
  await authorize(page, state, viewer);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });

  // The entry's primary part opens the view; newest first, the first one open.
  await page.getByTestId("waiting-link").click();
  const rows = page.getByTestId("waiting-row");
  await expect(rows).toHaveCount(5);
  await expect(rows.nth(0)).toHaveAttribute("data-ref", newest);
  await expect(rows.nth(0)).not.toContainText("###");
  await expect(rows.nth(1)).toHaveAttribute("data-ref", middle);
  await expect(rows.nth(2)).toHaveAttribute("data-ref", oldest);
  // The address names the board by id: a slug can pass to another board.
  const boardId = ((await rpc(state, "get_board", { board })) as { board: { id: string } }).board.id;
  await expect(page).toHaveURL(new RegExp(`#/waiting/b/${boardId}/i/${number(newest)}$`));
  const selected = page.locator('[data-testid="waiting-row"][aria-selected="true"]');
  await expect(selected).toHaveAttribute("data-ref", newest);
  const panel = page.locator('[data-testid="waiting-pane"] [data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-item", number(newest));
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(panel).toHaveAttribute("data-layout", "pane");

  // J, K, Arrow Down move the selection and the panel follows; Enter goes into the panel;
  // Esc comes back to the list, the panel still open.
  const list = page.getByTestId("waiting-rows");
  await list.focus();
  for (const [key, ref] of [["j", middle], ["k", newest], ["ArrowDown", middle]] as const) {
    await page.keyboard.press(key);
    await expect(selected).toHaveAttribute("data-ref", ref);
    await expect(panel).toHaveAttribute("data-item", number(ref));
  }
  await expect(list).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(panel).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(list).toBeFocused();
  await expect(panel).toHaveAttribute("data-item", number(middle));

  // Answer the selected structured wait in the panel, with the list scrolled.
  await expect(rows).toHaveCount(5);
  const scrolled = await list.evaluate((el) => {
    el.scrollTop = 12;
    return el.scrollTop;
  });
  expect(scrolled, "the list scrolls in a short window").toBeGreaterThan(0);
  const answers: Array<{ params?: { wait?: string } }> = [];
  page.on("request", (r) => {
    const body = r.url().endsWith("/api/v1/rpc") ? (r.postDataJSON() as { method?: string; params?: { wait?: string } }) : null;
    if (body?.method === "answer_wait") answers.push(body);
  });
  const form = panel.locator('[data-testid="waiting-questions-form"]');
  await form.getByLabel("SQLite").check();
  await rpc(state, "set_waiting", { item: middle, agent: state.agent.name, question: "New sibling?" }, asker);
  await expect(panel.getByTestId("waiting-text")).toHaveText("New sibling?");
  await expect(form.getByLabel("SQLite")).toBeChecked();
  await expect(selected).toHaveAttribute("data-ref", middle);
  await form.locator('[data-testid="question-form-submit"]').click();
  const row = (ref: string) => page.locator(`[data-testid="waiting-row"][data-ref="${ref}"]`);
  await expect(row(middle)).toHaveAttribute("data-mark", "Answered");
  await expect(selected).toHaveAttribute("data-ref", oldest);
  await expect(panel).toHaveAttribute("data-item", number(oldest));
  await expect(panel).toBeFocused();
  expect(answers).toHaveLength(1);
  expect(answerWait).toMatch(/^wqt_/);
  expect(answers[0]?.params?.wait).toBe(answerWait);
  expect(await list.evaluate((el) => el.scrollTop)).toBe(scrolled);
  await expect.poll(async () => (await rpc(state, "get_item", { item: middle })).item.waits.map((wait: { agent: { id: string } }) => wait.agent.id)).toEqual([state.agent.id]);
  await expect(rows).toHaveCount(5);

  // The chevron opens the quick view, and the address stays.
  const before = page.url();
  await page.getByTestId("waiting-toggle").click();
  await expect(page.getByTestId("waiting-panel")).toBeVisible();
  expect(page.url()).toBe(before);
  const quick = page.getByTestId("waiting-panel").locator("li").filter({ hasText: "Choose the cache" });
  await expect(quick.getByTestId("waiting-question")).toHaveText("1 question: open the project");
  await expect(quick.getByTestId("waiting-answer")).toHaveCount(0);
  await page.getByTestId("waiting-toggle").click();

  const target = { item: newest, wait: await waitId(newest) };
  await rpc(state, "clear_waiting", target, asker);
  await expect(row(newest)).toHaveAttribute("data-mark", "Cleared");
  await expect(selected).toHaveAttribute("data-ref", oldest);

  const clearWait = await waitId(oldest);
  const clear = page.waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && r.postDataJSON()?.method === "clear_waiting");
  await page.getByTestId("waiting-clear").click();
  expect(clearWait).toMatch(/^wqt_/);
  expect((await clear).postDataJSON().params.wait).toBe(clearWait);
  await expect(row(oldest)).toHaveAttribute("data-mark", "Answered");
  await page.getByTestId("waiting-refresh").click();
  await expect(rows).toHaveCount(2);
  await rpc(state, "reactivate_wait", target, asker);
  await page.getByTestId("waiting-toggle").click();
  await quick.getByTestId("waiting-entry").click();
  const choices = page.getByTestId("waiting-questions-form");
  await choices.getByLabel("SQLite").check();
  await choices.getByTestId("question-form-submit").click();
  await expect.poll(() => answers[1]?.params?.wait).toBe(target.wait);
  await expect(choices).toHaveCount(0);
  await page.reload();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-loaded", "true");
  await expect(choices).toHaveCount(0);
  expect(answers).toHaveLength(2);
  expect(errors).toEqual([]);
});

test("a reactivated wait discards the previous history response", async ({ page }) => {
  const state = readState();
  const viewer = await newAgent(state, "reactivated-viewer", "human");
  const asker = await newAgent(state, "reactivated-asker");
  const board = await createBoard(state, "reactivated");
  await joinBoard(state, board, viewer);
  await joinBoard(state, board, asker);
  const { item } = await createTask(state, board, "Confirm the window");
  const ref = `${board}#${item.number}`;
  const waiting = await rpc(state, "set_waiting", { item: ref, agent: viewer.agent.name, question: "Is Thursday still the window?" }, asker);
  const wait = waiting.item.wait_id;
  const historyHeld = Promise.withResolvers<void>();
  const releaseHistory = Promise.withResolvers<void>();
  const releaseList = Promise.withResolvers<void>();
  let holdReads = false;
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "query_items" || method === "get_item") {
      if (holdReads) await releaseList.promise;
    } else if (method === "item_history" && params.limit === 20 && params.item === item.id && !holdReads) {
      const response = await route.fetch();
      holdReads = true;
      historyHeld.resolve();
      await releaseHistory.promise;
      return route.fulfill({ response });
    }
    await route.fallback();
  });
  await authorize(page, state, viewer);
  await page.goto(`${state.httpUrl}/#/waiting/b/${board}/i/${item.number}`);
  const panel = page.getByTestId("waiting-pane").getByTestId("item-panel");
  await expect(panel.getByTestId("waiting-clear")).toBeVisible();
  await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live");
  await rpc(state, "clear_waiting", { item: ref, wait }, asker);
  await historyHeld.promise;
  await expect(panel.getByTestId("waiting-clear")).toHaveCount(0);
  const reactivated = await rpc(state, "reactivate_wait", { item: ref, wait }, asker);
  expect(reactivated.item.wait_id).toBe(wait);
  await expect(panel.getByTestId("waiting-clear")).toBeVisible();

  const delivered = page.waitForResponse((response) => {
    const body = response.request().postDataJSON();
    return body?.method === "item_history" && body.params.limit === 20;
  });
  releaseHistory.resolve();
  await (await delivered).finished();
  await frames(page);
  const row = page.locator(`[data-testid="waiting-row"][data-ref="${ref}"]`);
  await expect(page.locator('[data-testid="waiting-row"][data-mark]')).toHaveCount(0);
  releaseList.resolve();
  await expect(row).toHaveCount(1);
  await expect(row).not.toHaveAttribute("data-mark");
});

async function waitingFixture(page: Page, prefix: string) {
  const state = readState();
  const viewer = await newAgent(state, `${prefix}-viewer`, "human");
  const asker = await newAgent(state, `${prefix}-asker`);
  const board = await createBoard(state, prefix);
  await joinBoard(state, board, viewer);
  await joinBoard(state, board, asker);
  const ask = async (title: string) => {
    const { item } = await createTask(state, board, title);
    const ref = `${board}#${item.number}`;
    const { item: waiting } = await rpc(state, "set_waiting", { item: ref, agent: viewer.agent.name, question: "Can we proceed?" }, asker);
    return { item, ref, wait: waiting.wait_id, version: waiting.version, row: page.getByTestId("waiting-row").and(page.locator(`[data-ref="${ref}"]`)) };
  };
  await authorize(page, state, viewer);
  return { state, asker, ask, url: `${state.httpUrl}/#/waiting` };
}

function nextFeed(page: Page, id: string, active: boolean, version = 0) {
  return page.waitForResponse(async (response) => {
    const request = response.request();
    if (!request.url().endsWith("/api/v1/rpc") || request.postDataJSON()?.method !== "find_items" || !response.ok()) return false;
    const { result } = (await response.json()) as { result: { items: { id: string; version: number }[] } };
    const card = result.items.find((card) => card.id === id);
    return active ? card !== undefined && card.version >= version : card === undefined;
  });
}

test("the feed cancels a stale mark without opening the board", async ({ page }) => {
  const { state, asker, ask, url } = await waitingFixture(page, "feed-reactivation");
  const { item, ref, wait, version, row } = await ask("Confirm the window");
  const historyHeld = Promise.withResolvers<void>();
  const releaseHistory = Promise.withResolvers<void>();
  const releasePages = Promise.withResolvers<void>();
  let holdPages = false;
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "query_items" && holdPages) await releasePages.promise;
    if (method === "item_history" && params.item === item.id && params.limit === 20) {
      const response = await route.fetch();
      holdPages = true;
      historyHeld.resolve();
      await releaseHistory.promise;
      return route.fulfill({ response });
    }
    await route.fallback();
  });
  await page.goto(url);
  await expect(row).toBeVisible();
  await expect(page.getByTestId("waiting-pages-state")).toHaveCount(0);
  await expect(page.getByTestId("item-panel")).toHaveCount(0);
  await rpc(state, "clear_waiting", { item: ref, wait }, asker);
  await historyHeld.promise;
  const feedActive = nextFeed(page, item.id, true, version + 2);
  const reactivated = await rpc(state, "reactivate_wait", { item: ref, wait }, asker);
  expect(reactivated.item.wait_id).toBe(wait);
  await feedActive;
  await frames(page);

  const delivered = page.waitForResponse((response) => {
    const body = response.request().postDataJSON();
    return body?.method === "item_history" && body.params.limit === 20;
  });
  releaseHistory.resolve();
  await (await delivered).finished();
  await frames(page);
  await expect(row).toBeVisible();
  const marks = await page.locator('[data-testid="waiting-row"][data-mark]').count();
  expect(marks).toBe(0);
  releasePages.resolve();
  await expect(row).toBeVisible();
  await expect(row).not.toHaveAttribute("data-mark");
});

test("a wait shown by the feed keeps its mark when the first pages arrive", async ({ page }) => {
  const { state, asker, ask, url } = await waitingFixture(page, "first-page-clear");
  const { item, ref, wait, row } = await ask("Confirm the window");
  const releasePages = Promise.withResolvers<void>();
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON().method === "query_items") await releasePages.promise;
    await route.fallback();
  });
  await page.goto(url);
  await expect(row).toBeVisible();
  await expect(page.getByTestId("waiting-pages-state")).toHaveAttribute("data-state", "loading");
  const feedCleared = nextFeed(page, item.id, false);
  await rpc(state, "clear_waiting", { item: ref, wait }, asker);
  await feedCleared;
  releasePages.resolve();
  await expect(page.getByTestId("waiting-pages-state")).toHaveCount(0);
  await expect(row).toHaveAttribute("data-mark", "Cleared");
});

test("a shown Waiting row drops its board identity when access is denied", async ({ page }) => {
  const state = readState();
  const viewer = await newAgent(state, "reader", "human");
  const board = await createBoard(state, "delivery");
  await joinBoard(state, board, viewer);
  const { item } = await createTask(state, board, "Prepare release");
  await rpc(state, "update_board", { board, icon: "rocket", color: "#12ab34" });
  await rpc(state, "set_waiting", { item: item.id, agent: viewer.agent.name, question: "Ready?" });

  const deny = Promise.withResolvers<void>();
  const refresh = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  let denied = false;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "get_board_view" && params.board === item.board_id) {
      await deny.promise;
      denied = true;
      return route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board not found" } } });
    }
    if (denied && method === "query_items" && params.filter === "waiting:@me") {
      refresh.resolve();
      await release.promise;
      return route.fulfill({ json: { ok: true, result: { items: [] } } });
    }
    return route.fallback();
  });

  await authorize(page, state, viewer);
  await page.goto(`${state.httpUrl}/#/waiting`);
  const row = page.getByTestId("waiting-row");
  try {
    await expect(row).toHaveAttribute("data-ref", `${board}#${item.number}`);
    await expect(row.locator(".entity-icon")).toHaveAttribute("style", /#12ab34/);
    deny.resolve();
    await refresh.promise;
    await expect(row).toHaveAttribute("data-ref", `#${item.number}`);
    await expect(row.locator(".waiting-row-slug")).toBeEmpty();
    await expect(row.locator(".entity-icon")).toHaveCount(0);
  } finally {
    deny.resolve();
    release.resolve();
  }
});
