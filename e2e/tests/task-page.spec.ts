// The task page and the Space peek: one path through the surface.
import { expect, test, type Page } from "@playwright/test";
import { pickItemAction, authorize, boardUrl, createBoard, createProjectItem, createTask, getItem, joinBoard, newAgent, openFeedGroups, readState, rpc } from "../helpers";

const panel = (page: Page) => page.getByTestId("item-panel");

test("a click opens the task page with a sticky gutter; J/K walk the filtered view; Esc returns; Space peeks; a revision restores", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const board = await createBoard(state, "task-page");
  const tasks = [];
  for (const title of ["match one", "other", "match two", "match three"]) tasks.push(await createTask(state, board, title));
  const ref = `${board}#${tasks[2].item.number}`;
  for (const text of ["first text", "second text"]) await rpc(state, "update_item", { item: ref, description: text });
  for (let i = 0; i < 60; i += 1) await rpc(state, "add_comment", { item: ref, body: `Comment ${i}` });
  await authorize(page, state);
  await page.goto(boardUrl(state, board));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });

  // A filtered view; a click opens the page over it.
  await page.getByTestId("board-search").fill("match");
  await expect(page.locator("article.card")).toHaveCount(3);
  const order = await page.locator("article.card").evaluateAll((els) => els.map((el) => el.getAttribute("data-ref") ?? ""));
  const at = order.indexOf(ref);
  const opened = page.locator(`article.card[data-ref="${ref}"]`);
  await opened.focus();
  await page.keyboard.press("Enter");
  await expect(panel(page)).toHaveAttribute("data-layout", "page");
  await expect(page.locator("main.board")).toHaveAttribute("inert", "");
  await expect(page.getByTestId("page-position")).toHaveText(`${at + 1} / 3`);

  // The gutter stays put while the lane scrolls.
  const gutter = page.getByTestId("page-gutter");
  const top = (await gutter.boundingBox())!.y;
  await page.locator(".item-page .item-body").evaluate((el) => el.scrollBy(0, 2000));
  await expect.poll(async () => Math.abs((await gutter.boundingBox())!.y - top)).toBeLessThan(80);

  // Copy the ID and the branch name.
  await pickItemAction(page, "page-copy-ref");
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(ref);
  await pickItemAction(page, "page-copy-branch");
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(`${board}-${tasks[2].item.number}-match-two`);

  // Comments render oldest to newest, with the composer below the feed.
  await expect(panel(page).getByTestId("comment-body").first()).toHaveText("Comment 0");
  await expect(panel(page).getByTestId("comment-body").last()).toHaveText("Comment 59");
  expect((await panel(page).getByTestId("feed").boundingBox())!.y).toBeLessThan((await panel(page).getByTestId("comment-form").boundingBox())!.y);

  // Restore the first revision of the description.
  await openFeedGroups(page);
  const toggles = page.getByTestId("revision-toggle");
  await expect(toggles).toHaveCount(2);
  const revisions = (await toggles.evaluateAll((els) => els.map((el) => Number(el.getAttribute("data-revision"))))).sort((a, b) => a - b);
  const first = revisions[0];
  await page.locator(`[data-testid="revision-toggle"][data-revision="${first}"]`).click();
  await page.getByTestId("revision-restore").click();
  await expect(page.getByTestId("revision-restored")).toBeVisible();
  await expect.poll(async () => (await getItem(state, ref)).item.description).toBe("first text");

  // A restore from text that another session changed meanwhile is refused (`if_version`): the
  // newer text stays. The other session's edit lands between the restore's read and its write.
  await page.getByTestId("revision-close").click();
  const second = revisions[1];
  await page.locator(`[data-testid="revision-toggle"][data-revision="${second}"]`).click();
  let raced = false;
  await page.route("**/api/v1/rpc", async (route) => {
    const body = route.request().postDataJSON() as { method?: string } | null;
    if (!raced && body?.method === "update_item") {
      raced = true;
      await rpc(state, "update_item", { item: ref, description: "newer text" });
    }
    await route.continue();
  });
  await page.getByTestId("revision-restore").click();
  await expect(page.getByTestId("item-notice")).toContainText("changed meanwhile");
  await page.unroute("**/api/v1/rpc");
  expect((await getItem(state, ref)).item.description).toBe("newer text");

  // J and K walk the filtered view (never the task the filter hides).
  await panel(page).focus();
  const step = at === 2 ? "k" : "j";
  await page.keyboard.press(step);
  await expect(page.getByTestId("item-ref")).toHaveText(order[step === "j" ? at + 1 : at - 1] ?? "");
  await page.keyboard.press(step === "j" ? "k" : "j");
  await expect(page.getByTestId("item-ref")).toHaveText(ref);

  // Esc returns to the view: its filter, and the card focused again.
  await page.keyboard.press("Escape");
  await expect(panel(page)).toHaveCount(0);
  await expect(opened).toBeFocused();
  expect(page.url()).toContain("q=match");

  // Space peeks the focused card over the view; Enter on the peek opens the page; Esc closes.
  await page.keyboard.press(" ");
  await expect(panel(page)).toHaveAttribute("data-layout", "peek");
  await expect(page.locator("main.board")).not.toHaveAttribute("inert", "");
  await panel(page).focus();
  await page.keyboard.press("Enter");
  await expect(panel(page)).toHaveAttribute("data-layout", "page");
  await page.keyboard.press("Escape");
  await expect(panel(page)).toHaveCount(0);
});

// Comment threads: reply, resolve with an answer and reopen on the task
// page, each seen live, without a reload, by a second session and done once.
test("a thread takes a reply, resolves with an answer and reopens; a second session follows live", async ({ page, browser }) => {
  const state = readState();
  const board = await createBoard(state, "threads");
  const agent = await newAgent(state, "threads-agent");
  await joinBoard(state, board, agent);
  const task = await createTask(state, board, "threaded task");
  const ref = `${board}#${task.item.number}`;
  const peer = await createTask(state, board, "Cache policy");
  const target = `${board}#${peer.item.number}`;
  const description = `See **${target}**.`;
  const question = `Which cache do we use? ${target}`;
  const answer = `The LRU one. ${target}`;
  await rpc(state, "update_item", { item: ref, description });
  const root = (await rpc(state, "add_comment", { item: ref, body: question }, agent)).comment;
  const first = (await rpc(state, "add_comment", { item: ref, body: answer, reply_to: root.id }, agent)).comment;
  const url = `${boardUrl(state, board)}/i/${task.item.number}`;
  await authorize(page, state);
  await page.goto(url);
  const second = await browser.newContext();
  const other = await second.newPage();
  await authorize(other, state);
  await other.goto(url);
  const thread = (p: Page) => panel(p).locator(`[data-testid="comment"][data-id="${root.id}"]`);
  const replies = (p: Page) => thread(p).locator('[data-testid="thread-reply"]');
  const links = (view: Page) => panel(view).locator("a.md-ref-chip");
  for (const p of [page, other]) {
    await expect(panel(p)).toHaveAttribute("data-layout", "page", { timeout: 15_000 });
    // The reply is under its root, never an entry of its own.
    await expect(replies(p)).toHaveText([/The LRU one\./]);
    await expect(panel(p).locator('[data-testid="comment"]')).toHaveCount(1);
    await expect(links(p)).toHaveText(Array(3).fill(`${target} Cache policy`));
  }
  const link = panel(page).getByTestId("item-description").getByRole("link");
  await link.focus();
  await rpc(state, "update_item", { item: target, title: "Eviction policy" });
  for (const view of [page, other]) {
    await expect(links(view)).toHaveText(Array(3).fill(`${target} Eviction policy`));
  }
  await expect(link).toBeFocused();
  await expect(link).toHaveAccessibleName(new RegExp(`^${target}, .+: Eviction policy$`));
  expect((await getItem(state, ref)).item.description).toBe(description);

  // Reply from the composer: shown once in this session, and live in the other.
  await thread(page).getByTestId("thread-reply-open").click();
  await thread(page).getByTestId("thread-reply-text").pressSequentially("Agreed, LRU.");
  await thread(page).getByTestId("thread-reply-send").click();
  for (const p of [page, other]) {
    await expect(replies(p)).toHaveText([/The LRU one\./, /Agreed, LRU\./]);
    await expect(thread(p).getByTestId("thread-reply-pending")).toHaveCount(0);
  }
  const listed = async () => (await rpc(state, "list_comments", { item: ref })).items as Array<Record<string, unknown>>;
  expect((await listed()).filter((c) => c.reply_to === root.id).map((c) => c.body)).toEqual([answer, "Agreed, LRU."]);
  expect((await listed()).find((entry) => entry.id === root.id)?.body).toBe(question);

  // Resolve with the first reply as the answer: one line, by whom, the answer kept in view.
  await replies(page).first().getByTestId("thread-resolve-with").click();
  for (const p of [page, other]) {
    await expect(thread(p)).toHaveAttribute("data-resolved", "true");
    await expect(thread(p).getByTestId("thread-resolved-by")).toHaveText(`Resolved by @${state.agent.name}`);
    await expect(replies(p)).toHaveText([/The LRU one\./]);
    await expect(replies(p).getByTestId("thread-answer")).toHaveText("Answer");
    await expect(thread(p).getByTestId("thread-reply-open")).toHaveCount(0);
  }
  let rootNow = (await listed()).find((c) => c.id === root.id);
  expect(rootNow?.resolved_by_comment).toBe(first.id);
  expect((rootNow?.resolved_by as { id?: string } | undefined)?.id).toBe(state.agent.id);

  // The other session expands the line and reopens: the whole thread comes back here too.
  await thread(other).getByTestId("thread-resolved-line").click();
  await expect(replies(other)).toHaveCount(2);
  await thread(other).getByTestId("thread-reopen").click();
  for (const p of [page, other]) {
    await expect(thread(p)).toHaveAttribute("data-resolved", "false");
    await expect(thread(p).getByTestId("thread-resolve")).toBeVisible();
    await expect(replies(p)).toHaveCount(2);
  }
  rootNow = (await listed()).find((c) => c.id === root.id);
  expect(rootNow?.resolved_at).toBeUndefined();
  expect(rootNow?.resolved_by_comment).toBeUndefined();

  // An agent's reply and a new root arrive live, in order, once each.
  await rpc(state, "add_comment", { item: ref, body: "Closing the loop.", reply_to: root.id }, agent);
  await rpc(state, "add_comment", { item: ref, body: "A new question." }, agent);
  await expect(replies(page)).toHaveText([/The LRU one\./, /Agreed, LRU\./, /Closing the loop\./]);
  await expect(panel(page).locator('[data-testid="comment"]')).toHaveCount(2);
  await second.close();
  await link.press("Enter");
  await expect(page).toHaveURL(`${boardUrl(state, board)}/i/${peer.item.number}`);
});

test("the Sub-tasks block: three sub-tasks from the keyboard, then the ring and the card chip follow a child's move live", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "subtasks");
  const parent = await createTask(state, board, "Ship it", { priority: "high" as never });
  const ref = `${board}#${parent.item.number}`;
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${parent.item.number}`);
  const block = page.getByTestId("subtasks-section");
  await expect(block).toBeVisible({ timeout: 15_000 });
  // Keyboard only: Enter on "Add sub-task", then a title and Enter, three times; the field stays open.
  await block.getByTestId("subtasks-add").focus();
  await page.keyboard.press("Enter");
  const field = block.getByTestId("subtasks-add-title");
  await expect(field).toBeFocused();
  for (const title of ["One", "Two", "Three"]) {
    await page.keyboard.type(title);
    await page.keyboard.press("Enter");
    await expect(field).toHaveValue("");
    await expect(field).toBeFocused();
  }
  await expect(block.getByTestId("subtask-row")).toHaveCount(3);
  await expect(block.getByTestId("subtasks-progress")).toHaveText("0/3");
  // Each takes the parent and its priority, never labels.
  const kids = (await rpc(state, "list_items", { board, kind: "task", parent: ref })).items as { number: number; priority: string; parent_id?: string; labels?: string[] }[];
  expect(kids.map((kid) => [kid.priority, kid.parent_id, (kid.labels ?? []).length])).toEqual(kids.map(() => ["high", parent.item.id, 0]));
  // Another session finishes one: the ring, then (back on the board) the card's chip, with no reload.
  await rpc(state, "move_item", { item: `${board}#${kids[0]?.number}`, to: { status: "Done" } });
  await expect(block.getByTestId("subtasks-progress")).toHaveText("1/3");
  await field.press("Escape");
  await page.getByTestId("item-close").click();
  const chip = page.locator(`article.card[data-ref="${ref}"] [data-children]`);
  await expect(chip).toHaveText("1/3");
  await rpc(state, "move_item", { item: `${board}#${kids[1]?.number}`, to: { status: "Done" } });
  await expect(chip).toHaveText("2/3");
});

test("a sub-task retried after a lost answer replays its first create: one sub-task, its first parameters, no refusal", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "subtasks-retry");
  const parent = await createTask(state, board, "Retry me", { priority: "high" as never });
  const ref = `${board}#${parent.item.number}`;
  // The first create reaches the daemon, and its answer is lost.
  let lost = false;
  await page.route(
    (url) => url.pathname === "/api/v1/rpc",
    async (route) => {
      const body = route.request().postDataJSON() as { method?: string } | null;
      if (body?.method !== "create_item" || lost) return route.continue();
      lost = true;
      await route.fetch();
      return route.abort("connectionreset");
    },
  );
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${parent.item.number}`);
  const block = page.getByTestId("subtasks-section");
  await expect(block).toBeVisible({ timeout: 15_000 });
  await block.getByTestId("subtasks-add").click();
  const field = page.getByTestId("subtasks-add-title");
  await expect(field).toBeFocused();
  await page.keyboard.type("Exactly once");
  await page.keyboard.press("Enter");
  await expect.poll(() => lost).toBe(true);
  await expect(field).toHaveValue("Exactly once");
  // The parent changes before the retry: the retry still sends its first parameters with its key.
  await rpc(state, "update_item", { item: ref, priority: "low" });
  await expect(page.locator('[data-testid="signed-in"]')).not.toHaveAttribute("data-state", "reconnecting", { timeout: 15_000 });
  await expect(async () => {
    await field.press("Enter");
    await expect(field).toHaveValue("", { timeout: 2_000 });
  }).toPass({ timeout: 15_000 });
  const kids = (await rpc(state, "list_items", { board, kind: "task", parent: ref })).items as { title: string; priority: string }[];
  expect(kids.map((kid) => [kid.title, kid.priority])).toEqual([["Exactly once", "high"]]);
});

test("two sessions share live task and project favorites across layouts", async ({ page, browser }) => {
  test.setTimeout(90_000);
  const state = readState();
  const viewer = await newAgent(state, "favorites", "human");
  const board = await createBoard(state, "favorites");
  const task = (await createTask(state, board, "Review the draft")).item;
  const project = (await createProjectItem(state, board, "Orchard launch")).item;
  const second = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  try {
    const other = await second.newPage();
    await authorize(page, state, viewer);
    await authorize(other, state, viewer);
    await page.goto(`${boardUrl(state, board)}/i/${task.number}`);
    const star = page.getByTestId("favorite-toggle");
    await expect(star).toHaveAttribute("aria-pressed", "false");
    await other.goto(boardUrl(state, board));
    const link = other.getByTestId("left-nav").getByRole("link", { name: "Favorites", exact: true });
    await link.click();
    await expect(link).toHaveAttribute("aria-current", "page");
    await expect(other.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live", { timeout: 15_000 });
    const empty = other.getByText("No favorites yet.", { exact: true });
    await expect(empty).toBeVisible({ timeout: 15_000 });
    await star.click();
    await expect(other.locator(`article.card[data-task="${task.id}"]`)).toBeVisible({ timeout: 15_000 });

    await other.getByTestId("kind-toggle").getByRole("link", { name: "Projects" }).click();
    await expect(other.getByTestId("unified")).toHaveAttribute("data-kind", "project");
    await expect(empty).toBeVisible({ timeout: 15_000 });
    await page.goto(`${boardUrl(state, board, "project")}/i/${project.number}`);
    await expect(page.getByTestId("project-page")).toBeVisible();
    await expect(star).toHaveAttribute("aria-pressed", "false");
    await panel(page).focus();
    await page.keyboard.press("Alt+f");
    await expect(other.locator(`article.card[data-task="${project.id}"]`)).toBeVisible({ timeout: 15_000 });
    await expect(star).toHaveAttribute("aria-pressed", "true");
    await other.getByTestId("view-toggle").getByRole("button", { name: "List", exact: true }).click();
    const row = other.getByTestId("grouped-row").filter({ hasText: project.title });
    await expect(row).toBeVisible();
    const search = other.getByTestId("board-search");
    await search.fill("zzzzzzzzzz");
    await expect(row).toHaveCount(0);
    await search.fill("Orchard");
    await row.click();
    const address = `${state.httpUrl}/#/favorites/projects`;
    await expect(other).toHaveURL(`${address}/b/${board}/i/${project.number}?q=Orchard`);
    await other.getByRole("tab", { name: "Activity", exact: true }).click();
    await expect(other).toHaveURL(`${address}/b/${board}/i/${project.number}/activity?q=Orchard`);
    await other.getByTestId("item-close").click();
    await expect(other).toHaveURL(`${address}?q=Orchard`);
    await joinBoard(state, board, viewer);
    await other.reload();
    await expect(search).toHaveValue("Orchard");
    await expect(row).toBeVisible({ timeout: 15_000 });
    await row.click();
    const otherStar = other.getByTestId("favorite-toggle");
    await expect(otherStar).toHaveAttribute("aria-pressed", "true");
    await other.getByRole("tab", { name: "Activity", exact: true }).click();
    const draft = other.getByTestId("comment-text");
    await draft.fill("Keep this draft");
    await rpc(state, "update_board", { board, slug: `${board}-renamed` });
    await expect(other).toHaveURL(`${address}/b/${board}-renamed/i/${project.number}/activity?q=Orchard`);
    await expect(other.getByTestId("unsaved-sections")).toHaveCount(0);
    await expect(draft).toContainText("Keep this draft");
    await draft.fill("");
    await otherStar.click();
    await expect(star).toHaveAttribute("aria-pressed", "false", { timeout: 15_000 });
    await expect(otherStar).toHaveAttribute("aria-pressed", "false");
    await expect(row).toHaveCount(0);
    await expect(panel(other)).toBeVisible();
  } finally {
    await second.close();
  }
});
