// The "Waiting on you" view: the header entry's primary
// part opens it; the list shows the waits on the viewer newest first, the
// first one selected and open in the main panel; J, K and the arrows move the
// selection, Enter goes into the panel and Esc back to the list; an answer
// ends the wait, its marked row stays and the next row takes the
// selection, with the list's scroll kept; the entry's chevron
// still opens the quick view.
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, joinBoard, newAgent, readState, rpc } from "../helpers";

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
    const created = await createTask(state, board, title);
    const ref = `${board}#${created.item.number}`;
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
  const waitId = async (ref: string): Promise<string> => (await rpc(state, "get_item", { item: ref })).item.wait_id;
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
  await expect.poll(async () => ((await rpc(state, "get_item", { item: middle })).item as { waiting_on?: unknown }).waiting_on).toBeUndefined();
  await expect(rows).toHaveCount(5);

  // The chevron opens the quick view, and the address stays.
  const before = page.url();
  await page.getByTestId("waiting-toggle").click();
  await expect(page.getByTestId("waiting-panel")).toBeVisible();
  expect(page.url()).toBe(before);
  await page.getByTestId("waiting-toggle").click();

  await rpc(state, "clear_waiting", { item: newest, wait: await waitId(newest) }, asker);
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
  expect(errors).toEqual([]);
});
