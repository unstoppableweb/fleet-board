// Structured waits: the smoke path through the web UI's
// question form. An agent asks the viewer a group of questions; the panel
// shows the form in place of the quick reply; one Submit answers them all
// (`answer_wait`, keyed); the wait clears, the feed shows the answer compactly,
// and a second tab with the form open says who answered.
import { type Page, type Route } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, joinBoard, newAgent, readState, rpc, type E2EState } from "../helpers";

const itemPanel = (page: Page) => page.locator('[data-testid="item-panel"]');

async function openItem(page: Page, state: E2EState, board: string, number: number): Promise<void> {
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${number}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
}

const QUESTIONS = [
  { id: "ship", header: "Release", question: "Ship **today**?", options: [{ label: "Yes" }, { label: "No", description: "Wait for QA" }], recommended: 0 },
  { id: "areas", header: "Areas", question: "Which areas need a review?", options: [{ label: "API" }, { label: "UI" }, { label: "Docs" }], multi_select: true },
  { id: "notes", header: "Notes", question: "Anything else?" },
];

test("a structured wait: the panel's form answers every question at once, and a second tab says who answered", async ({ page, browser }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  const board = await createBoard(state, "structured-wait");
  const asker = await newAgent(state, "wait-asker");
  await joinBoard(state, board, asker);
  const created = await createTask(state, board, "Ship the release");
  const ref = `${board}#${created.item.number}`;
  const sibling = await rpc(state, "set_waiting", { item: ref, agent: asker.agent.name, question: "Ready?" });
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  await panel.getByTestId("waiting-ask").click();
  const draft = panel.getByTestId("waiting-question-input");
  await draft.fill("Keep this draft");
  const release = Promise.withResolvers<void>();
  let finish: () => Promise<void>;
  const failRead = async (route: Route) => {
    if (route.request().postDataJSON().method !== "get_item") return route.continue();
    if (finish) return release.promise.then(() => route.abort());
    const response = await route.fetch();
    finish = () => route.fulfill({ response });
  };
  await page.route("**/api/v1/rpc", failRead);
  await rpc(state, "update_item", { item: ref, description: "Earlier read" });
  await expect.poll(() => typeof finish).toBe("function");
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Three questions", questions: QUESTIONS }, asker);
  const retry = panel.getByTestId("waiting-block").getByRole("button", { name: "Try again" });
  await expect(panel.getByTestId("waiting-block")).toHaveCount(2);
  await expect(retry).toHaveCount(0);
  await expect(panel.getByTestId("waiting-text")).toContainText(["3 questions"]);
  release.resolve();
  await expect(retry).toBeVisible();
  await finish!();
  await expect(panel.getByTestId("item-description")).toHaveText("Earlier read");
  await expect(retry).toBeVisible();
  await page.unroute("**/api/v1/rpc", failRead);
  await retry.click();
  await expect(panel.getByTestId("waiting-questions-form")).toBeVisible();
  await expect(draft).toHaveValue("Keep this draft");
  await panel.getByTestId("waiting-cancel").click();
  await rpc(state, "clear_waiting", { item: ref, wait: sibling.item.wait_id });

  // A second tab with the same form open, to see the first tab's answer arrive.
  const other = await browser.newPage();
  await openItem(other, state, board, created.item.number);
  await expect(other.locator('[data-testid="waiting-questions-form"] [data-testid="question"]')).toHaveCount(3);

  const form = panel.locator('[data-testid="waiting-questions-form"]');
  await expect(form.locator('[data-testid="question"]')).toHaveCount(3);
  // No quick reply for a structured wait; nothing is preselected (the recommended option is
  // only badged); the prompt is markdown.
  await expect(panel.locator('[data-testid="waiting-reply"]')).toHaveCount(0);
  const [ship, areas, notes] = [0, 1, 2].map((i) => form.locator('[data-testid="question"]').nth(i));
  await expect(ship.locator("input").first()).not.toBeChecked();
  await expect(ship.locator('[data-testid="question-prompt"] strong')).toHaveText("today");

  // Submit with questions unanswered: no request, a message on each, focus on the first.
  await form.locator('[data-testid="question-form-submit"]').click();
  await expect(form.locator('[data-testid="question-error"]')).toHaveCount(3);

  // Answer: Yes, two areas, a freeform note; what will be sent says so; Ctrl+Enter sends one
  // keyed answer_wait.
  await ship.getByLabel("Yes").check();
  await expect(ship.locator('[data-testid="question-error"]')).toHaveCount(0);
  await areas.getByLabel("API").check();
  await areas.getByLabel("Docs").check();
  await notes.locator('[data-testid="question-freeform-text"]').fill("Tag it v2.");
  await expect(form.locator('[data-testid="question-form-preview-line"]')).toHaveText(["Release → Yes", "Areas → API · Docs", "Notes → “Tag it v2.”"]);
  const sent = page.waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && (r.postDataJSON() as { method?: string })?.method === "answer_wait");
  await notes.locator('[data-testid="question-freeform-text"]').press("Control+Enter");
  const body = (await sent).postDataJSON() as { params: { wait?: string; answers: unknown[] }; meta?: { idempotency_key?: string } };
  expect(body.params.wait).toMatch(/^wqt_/);
  expect(body.params.answers).toEqual([
    { question_id: "ship", selected: [0] },
    { question_id: "areas", selected: [0, 2] },
    { question_id: "notes", freeform: "Tag it v2." },
  ]);
  expect(body.meta?.idempotency_key).toMatch(/^ui-/);

  // The wait clears: no form, no highlight; the feed shows the answer compactly.
  await expect(panel.locator('[data-testid="waiting-block"]')).toHaveCount(0);
  await expect(form).toHaveCount(0);
  const answered = panel.locator('[data-testid="comment"] [data-testid="answered-questions"]');
  await expect(answered.locator('[data-testid="answered-line"]')).toHaveText(["Release → Yes", "Areas → API · Docs", "Notes → Tag it v2."]);
  const item = (await rpc(state, "get_item", { item: ref })).item as { waiting_on?: unknown };
  expect(item.waiting_on).toBeUndefined();

  // The other tab shows who answered, without the untouched questions or a Submit button.
  const otherForm = other.locator('[data-testid="waiting-questions-form"]');
  await expect(otherForm).toHaveAttribute("data-state", "closed");
  await expect(otherForm.locator('[data-testid="question-form-status"]')).toHaveText(`Answered by @${state.agent.name}.`);
  await expect(otherForm.locator('[data-testid="question"]')).toHaveCount(0);
  await expect(otherForm.locator('[data-testid="question-form-submit"]')).toHaveCount(0);
  await other.close();
  expect(errors).toEqual([]);
});

test("a structured answer that fails to send: after the panel is closed and opened again, Submit resends the same key, and one answer is recorded", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "structured-retry");
  const asker = await newAgent(state, "retry-asker");
  await joinBoard(state, board, asker);
  const created = await createTask(state, board, "Retry the answer");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "One question", questions: [QUESTIONS[0]] }, asker);
  await openItem(page, state, board, created.item.number);
  const form = itemPanel(page).locator('[data-testid="waiting-questions-form"]');
  await expect(form.locator('[data-testid="question"]')).toHaveCount(1);
  await form.getByLabel("Yes").check();

  // The first send fails on the way (the daemon never sees it); the draft stays.
  const keys: string[] = [];
  let fail = true;
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string; meta?: { idempotency_key?: string } };
    if (body.method !== "answer_wait") return route.continue();
    keys.push(body.meta?.idempotency_key ?? "");
    if (fail) {
      fail = false;
      return route.abort();
    }
    return route.continue();
  });
  await form.locator('[data-testid="question-form-submit"]').click();
  await expect(form.locator('[data-testid="question-form-error"]')).toBeVisible();
  await expect(form).toHaveAttribute("data-state", "open");
  await expect(form.locator('[data-testid="question-option"] input').first()).toBeChecked();

  // Close the panel and open it again (in the page): the draft and its key are kept.
  await page.keyboard.press("Escape");
  await expect(itemPanel(page)).toHaveCount(0);
  await page.evaluate((hash) => (location.hash = hash), new URL(`${boardUrl(state, board)}/i/${created.item.number}`).hash);
  await expect(form.locator('[data-testid="question"]')).toHaveCount(1);

  // Submit again: the same draft resends the same idempotency key (the daemon's replay of a
  // key is PR A's committed contract), and one structured answer is recorded.
  await form.locator('[data-testid="question-form-submit"]').click();
  await expect(itemPanel(page).locator('[data-testid="waiting-block"]')).toHaveCount(0);
  expect(keys).toHaveLength(2);
  expect(keys[0]).toMatch(/^ui-/);
  expect(keys[1]).toBe(keys[0]);
  const comments = (await rpc(state, "list_comments", { item: ref })) as { items: Array<{ structured?: unknown }> };
  expect(comments.items.filter((c) => c.structured !== undefined)).toHaveLength(1);
});

test("a stale form is refused: the asker replaces the group while its answer is on the way", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "structured-stale");
  const asker = await newAgent(state, "stale-asker");
  await joinBoard(state, board, asker);
  const created = await createTask(state, board, "Stale answer");
  const ref = `${board}#${created.item.number}`;
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "One question", questions: [QUESTIONS[2]] }, asker);
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  const form = panel.locator('[data-testid="waiting-questions-form"]');
  await form.locator('[data-testid="question-freeform-text"]').fill("My stale answer");

  // The asker replaces the group just before the answer reaches the daemon: the daemon refuses
  // it (the race guard: `wait` names the old group), and nothing is recorded.
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string };
    if (body.method === "answer_wait") await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "New question", questions: [{ ...QUESTIONS[2], question: "A new question?" }] }, asker);
    return route.continue();
  });
  await form.locator('[data-testid="question-form-submit"]').click();

  // The old form stays, closed, with its text and Submit disabled; the new group's form shows.
  const old = panel.locator('[data-testid="waiting-replaced-form"]');
  await expect(old).toHaveAttribute("data-state", "closed");
  await expect(old.locator('[data-testid="question-freeform-text"]')).toHaveText("My stale answer");
  await expect(old.locator('[data-testid="question-form-submit"]')).toBeDisabled();
  await expect(panel.locator('[data-testid="waiting-questions-form"] [data-testid="question-prompt"]')).toHaveText("A new question?");
  const comments = (await rpc(state, "list_comments", { item: ref })) as { items: Array<{ structured?: unknown }> };
  expect(comments.items.filter((c) => c.structured !== undefined)).toHaveLength(0);
});
