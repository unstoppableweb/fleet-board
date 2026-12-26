import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { pickItemAction, authorize, boardUrl, createBoard, createTask, getItem, joinBoard, newAgent, openBoard, readState, rpc, uniqueSlug, type E2EState } from "../helpers";
import { RpcError, type Credential } from "../rpc";

// Pull-request references on tasks (ARCHITECTURE §3): chips on cards and in
// the detail panel, add/remove in the panel, the board's PR filter and the
// cross-board "Find PR" in the navigation. Every test makes its own board and its own
// repository names, so `find_items` across boards sees only its own tasks.

const itemPanel = (page: Page) => page.locator('[data-testid="item-panel"]');
const card = (page: Page, ref: string) => page.locator(`article.card[data-ref="${ref}"]`);

/** A fresh `owner/repo` (valid GitHub names), unique to this run. */
function repo(name: string): string {
  return `${uniqueSlug("acme")}/${name}`;
}

async function openItem(page: Page, state: E2EState, board: string, number: number, as?: Credential): Promise<void> {
  await authorize(page, state, as);
  await page.goto(`${boardUrl(state, board)}/i/${number}`);
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
}

function watchErrors(page: Page): string[] {
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));
  page.on("console", (message) => {
    if (message.type() === "error") errors.push(`console: ${message.text()}`);
  });
  return errors;
}

/** The daemon's own message for a refused reference (the UI must show exactly it). */
async function refusal(state: E2EState, item: string, raw: string): Promise<string> {
  try {
    await rpc(state, "update_item", { item, add_pull_requests: [raw] });
  } catch (error) {
    if (error instanceof RpcError && error.code === "invalid_request") return error.message.slice(error.message.indexOf("): ") + 3);
    throw error;
  }
  throw new Error(`the daemon accepted ${raw}`);
}

test("cards show compact PR chips and the panel shows all, each linking to its GitHub pull request", async ({ page }) => {
  const state = readState();
  const errors = watchErrors(page);
  const board = await createBoard(state, "pr-chips");
  const api = repo("API");
  const lower = api.toLowerCase();
  const owner = lower.split("/")[0];
  const many = await createTask(state, board, "Ship the API", {
    status: "Queued",
    pull_requests: [`${api}#12`, `https://github.com/${api}/pull/7/files`, `${owner}/web#3`],
  });
  const one = await createTask(state, board, "One PR", { status: "Queued", pull_requests: [`${api}#40`] });
  const none = await createTask(state, board, "No PR", { status: "Queued" });
  // The daemon canonicalizes and sorts (owner, repo, number).
  expect(many.item.pull_requests).toEqual([`${lower}#7`, `${lower}#12`, `${owner}/web#3`]);

  await openBoard(page, state, board);
  const manyCard = card(page, `${board}#${many.item.number}`);
  // A card shows the first reference in full and counts the rest.
  await expect(manyCard.locator('[data-testid="pr-chip"]')).toHaveText([`${lower}#7`]);
  await expect(manyCard.locator('[data-testid="pr-more"]')).toHaveText("+2");
  await expect(manyCard.locator('[data-testid="pr-more"]')).toHaveAttribute("title", `${lower}#12, ${owner}/web#3`);
  await expect(manyCard.locator('[data-testid="card-prs"]')).toHaveAttribute("data-count", "3");
  const first = manyCard.locator('[data-testid="pr-chip"]').first();
  await expect(first).toHaveAttribute("href", `https://github.com/${lower}/pull/7`);
  await expect(first).toHaveAttribute("target", "_blank");
  await expect(first).toHaveAttribute("rel", "noopener noreferrer nofollow");
  await expect(card(page, `${board}#${one.item.number}`).locator('[data-testid="pr-chip"]')).toHaveText([`${lower}#40`]);
  await expect(card(page, `${board}#${one.item.number}`).locator('[data-testid="pr-more"]')).toHaveCount(0);
  await expect(card(page, `${board}#${none.item.number}`).locator('[data-testid="card-prs"]')).toHaveCount(0);

  // Clicking a chip opens a new tab, not the card's panel. No request leaves the
  // machine: github.com is answered locally, and the headless popup closed.
  await page.context().route("https://github.com/**", (route) => route.fulfill({ status: 200, contentType: "text/plain", body: "pull request" }));
  const popup = page.waitForEvent("popup");
  await first.click();
  const tab = await popup;
  await expect(tab).toHaveURL(`https://github.com/${lower}/pull/7`);
  await tab.close();
  await expect(itemPanel(page)).toHaveCount(0);

  // The panel lists every reference with its link.
  await manyCard.locator(".card-title").click();
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true");
  const chips = itemPanel(page).locator('[data-testid="pr-entry"] [data-testid="pr-chip"]');
  await expect(chips).toHaveText([`${lower}#7`, `${lower}#12`, `${owner}/web#3`]);
  expect(await chips.evaluateAll((links) => links.map((a) => a.getAttribute("href")))).toEqual([
    `https://github.com/${lower}/pull/7`,
    `https://github.com/${lower}/pull/12`,
    `https://github.com/${owner}/web/pull/3`,
  ]);
  await expect(itemPanel(page).locator('[data-testid="pr-count"]')).toHaveText("3");
  // Every link on the page is http(s), mailto or an in-app hash.
  const hrefs = await page.locator("a[href]").evaluateAll((links) => links.map((a) => a.getAttribute("href") ?? ""));
  expect(hrefs.filter((href) => !/^(https?:|mailto:|#)/i.test(href))).toEqual([]);
  expect(errors).toEqual([]);
});

test("the panel adds a reference in either form and removes one, confirmed over RPC; projects have no PR section", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pr-edit");
  const api = repo("Service");
  const lower = api.toLowerCase();
  const created = await createTask(state, board, "Link my PRs", { status: "Queued" });
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  const panel = itemPanel(page);
  await expect(panel.getByTestId("pr-section")).toBeHidden();

  // A GitHub URL with a trailing path, sent as typed: the daemon canonicalizes it.
  // The form opens from More actions and stays open after an add.
  await pickItemAction(page, "action-prs");
  await panel.locator('[data-testid="pr-input"]').fill(`https://github.com/${api}/pull/12/files`);
  await panel.locator('[data-testid="pr-add"]').click();
  await expect(panel.locator('[data-testid="pr-entry"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="pr-entry"]')).toHaveAttribute("data-pr", `${lower}#12`);
  await expect(panel.locator('[data-testid="pr-input"]')).toHaveValue("");
  await panel.locator('[data-testid="pr-input"]').fill(`${api.toUpperCase()}#3`);
  await panel.locator('[data-testid="pr-input"]').press("Enter");
  await expect(panel.locator('[data-testid="pr-entry"]')).toHaveCount(2);
  await expect(panel.locator('[data-testid="pr-entry"] [data-testid="pr-chip"]')).toHaveText([`${lower}#3`, `${lower}#12`]);
  expect((await getItem(state, ref)).item.pull_requests).toEqual([`${lower}#3`, `${lower}#12`]);
  // The board's card follows.
  await expect(card(page, ref).locator('[data-testid="pr-chip"]')).toHaveText([`${lower}#3`]);
  await expect(card(page, ref).locator('[data-testid="pr-more"]')).toHaveText("+1");

  const firstPr = panel.locator(`[data-testid="pr-entry"][data-pr="${lower}#3"]`);
  await firstPr.hover();
  await firstPr.getByTestId("pr-remove").click();
  await expect(panel.locator('[data-testid="pr-entry"]')).toHaveCount(1);
  expect((await getItem(state, ref)).item.pull_requests).toEqual([`${lower}#12`]);
  await panel.getByTestId("pr-entry").hover();
  await panel.getByTestId("pr-remove").click();
  await expect(panel.locator('[data-testid="pr-entry"]')).toHaveCount(0);
  expect((await getItem(state, ref)).item.pull_requests).toBeUndefined();

  // Each effective change is one item_updated naming pull_requests.
  const history = (await rpc(state, "item_history", { item: ref, limit: 100 })).items as Array<{ kind: string; data: { fields?: string[] } }>;
  expect(history.filter((e) => e.kind === "item_updated").map((e) => e.data.fields)).toEqual([["pull_requests"], ["pull_requests"], ["pull_requests"], ["pull_requests"]]);

  // A project has no PR section.
  const project = await rpc(state, "create_item", { board, kind: "project", title: "No PRs here" });
  await page.goto(`${boardUrl(state, board, "project")}/i/${project.item.number}`);
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText("No PRs here");
  await expect(itemPanel(page).locator('[data-testid="pr-section"]')).toHaveCount(0);
});

test("Find PR searches every board and opens the chosen item's panel on its board", async ({ page }) => {
  const state = readState();
  const first = await createBoard(state, "pr-find-a");
  const second = await createBoard(state, "pr-find-b");
  const api = repo("shared");
  const here = await createTask(state, first, "Here", { status: "Queued", pull_requests: [`${api}#5`] });
  const there = await createTask(state, second, "Over there", { status: "In Review", pull_requests: [`${api}#5`, `${api}#6`] });
  const other = await createTask(state, second, "Other PR", { status: "Done", pull_requests: [`${api}#6`] });
  await openBoard(page, state, first);

  const toggle = page.locator('[data-testid="find-pr-toggle"]');
  await toggle.click();
  const find = page.locator('[data-testid="find-pr"]');
  await find.locator('[data-testid="find-pr-input"]').fill(`https://github.com/${api.toUpperCase()}/pull/5`);
  await find.locator('[data-testid="find-pr-submit"]').click();
  const results = find.locator('[data-testid="find-pr-result"]');
  await expect(results).toHaveCount(2);
  await expect(results.first().locator(".find-ref")).toHaveCSS("font-family", /JetBrains Mono/);
  const texts = (await results.allTextContents()).map((t) => t.replace(/\s+/g, " ").trim()).sort();
  expect(texts).toEqual([`Queued ${first}#${here.item.number} Here`, `In Review ${second}#${there.item.number} Over there`].sort());

  // By repository: all three.
  await find.locator('[data-testid="find-pr-input"]').fill(api);
  await find.locator('[data-testid="find-pr-input"]').press("Enter");
  await expect(results).toHaveCount(3);
  await expect(find.locator(`[data-ref="${second}#${other.item.number}"] .find-status`)).toHaveText("Done");

  // An invalid query shows the daemon's message.
  await find.locator('[data-testid="find-pr-input"]').fill("not-a-repo");
  await find.locator('[data-testid="find-pr-submit"]').click();
  await expect(find.locator('[data-testid="find-pr-error"]')).toBeVisible();
  await expect(results).toHaveCount(0);

  await find.locator('[data-testid="find-pr-input"]').fill(`${api}#5`);
  await find.locator('[data-testid="find-pr-submit"]').click();
  await expect(results).toHaveCount(2);
  await find.locator(`[data-ref="${second}#${there.item.number}"]`).click();
  await expect(page).toHaveURL(new RegExp(`#/b/${second}/i/${there.item.number}$`));
  await expect(page.locator(`main.board[data-loaded="true"]`)).toBeVisible({ timeout: 15_000 });
  await expect(itemPanel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(itemPanel(page).locator('[data-testid="item-title"]')).toHaveText("Over there");
  await expect(itemPanel(page).locator('[data-testid="item-ref"]')).toHaveText(`${second}#${there.item.number}`);
  await expect(page.locator('[data-testid="find-pr"]')).toHaveCount(0);

  // The board picker offers it too.
  await page.goto(`${state.httpUrl}/#/`);
  await expect(page.locator('[data-testid="find-pr-toggle"]')).toBeVisible();
});

test("a reference added over RPC by another agent appears live on the card and in the open panel", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pr-live");
  const agent = await newAgent(state, "pr-live-agent");
  await joinBoard(state, board, agent);
  const api = repo("live");
  const lower = api.toLowerCase();
  const created = await createTask(state, board, "Watch me", { status: "Queued" });
  const ref = `${board}#${created.item.number}`;
  await openItem(page, state, board, created.item.number);
  await expect(itemPanel(page).locator('[data-testid="pr-entry"]')).toHaveCount(0);

  await rpc(state, "update_item", { item: ref, add_pull_requests: [`${api}#21`, `https://github.com/${api}/pull/20`] }, agent);
  await expect(card(page, ref).locator('[data-testid="pr-chip"]')).toHaveText([`${lower}#20`]);
  await expect(card(page, ref).locator('[data-testid="pr-more"]')).toHaveText("+1");
  await expect(itemPanel(page).locator('[data-testid="pr-entry"] [data-testid="pr-chip"]')).toHaveText([`${lower}#20`, `${lower}#21`]);
  // The activity feed names the references added, with their chips.
  const updated = itemPanel(page).locator('[data-testid="history-entry"][data-kind="item_updated"]').last();
  await expect(updated).toContainText("pull requests");
  await expect(updated.locator('[data-testid="pr-chip"]')).toHaveCount(2);
  await expect(updated).toContainText(`+${lower}#20`);
  await expect(updated).toContainText(`+${lower}#21`);

  await rpc(state, "update_item", { item: ref, remove_pull_requests: [`${api}#20`] }, agent);
  await expect(itemPanel(page).locator('[data-testid="pr-entry"]')).toHaveCount(1);
  await expect(card(page, ref).locator('[data-testid="pr-chip"]')).toHaveText([`${lower}#21`]);

  // The panel's next write uses the live version (if_version) and succeeds.
  await pickItemAction(page, "action-prs");
  await itemPanel(page).locator('[data-testid="pr-input"]').fill(`${api}#22`);
  await itemPanel(page).locator('[data-testid="pr-add"]').click();
  await expect(itemPanel(page).locator('[data-testid="pr-entry"]')).toHaveCount(2);
  await expect(itemPanel(page).locator('[data-testid="item-notice"]')).toHaveCount(0);
  expect((await getItem(state, ref)).item.pull_requests).toEqual([`${lower}#21`, `${lower}#22`]);
});
