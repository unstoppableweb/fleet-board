import { test, expect } from "../backstop";
import type { Page, Request } from "@playwright/test";
import { authorize, boardUrl, createBoard, createProjectItem, createTask, frames, holdBoardStream, joinBoard, newAgent, openBoard, readState, rpc, uniqueSlug } from "../helpers";

test("the task appears before the board tree and the tree causes zero layout shift", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "nav-shift");
  const { item } = await createTask(state, board, "Keep the page in place");
  await page.setViewportSize({ width: 1200, height: 844 });
  await authorize(page, state);
  await page.addInitScript(() => localStorage.setItem("board.nav.width.v1", JSON.stringify({ widthPx: 320 })));
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route(/\/assets\/LeftNav-[\w-]+\.js$/, async (route) => {
    await held;
    await route.continue();
  });
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`, { waitUntil: "domcontentloaded" });
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-loaded", "true");
  await expect(panel.locator('[data-testid="comment-text"][contenteditable]')).toBeVisible();
  await frames(page);
  const before = await panel.boundingBox();
  expect(before?.x).toBe(320);
  await expect(page.locator(".nav-slot")).toHaveCSS("width", "320px");
  await expect(page.getByTestId("left-nav")).toBeVisible();
  await expect(page.locator("#nav-boards")).toHaveCount(0);
  const finish = await page.evaluateHandle(() => {
    if (!PerformanceObserver.supportedEntryTypes.includes("layout-shift")) throw new Error("Layout shift measurement is unavailable");
    let shift = 0;
    const add = (entries: PerformanceEntry[]) => {
      for (const entry of entries) shift += (entry as PerformanceEntry & { value: number }).value;
    };
    const observer = new PerformanceObserver((list) => add(list.getEntries()));
    observer.observe({ type: "layout-shift" });
    return () => {
      add(observer.takeRecords());
      observer.disconnect();
      return shift;
    };
  });
  release();
  await expect(page.getByTestId("left-nav").locator('[aria-current="page"]')).toBeVisible();
  await frames(page);
  expect(await panel.boundingBox()).toEqual(before);
  expect(await finish.evaluate((read) => read())).toBe(0);
});

test("the shell works without the board tree and keeps the phone opener through loading", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "nav-shell");
  await authorize(page, state);
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route(/\/assets\/LeftNav-[\w-]+\.js$/, () => page.waitForEvent("close"));
  await page.route(/\/assets\/UnifiedView-[\w-]+\.js$/, async (route) => {
    await held;
    await route.continue();
  });
  await page.goto(boardUrl(state, board), { waitUntil: "domcontentloaded" });
  const nav = page.getByRole("navigation", { name: "Boards and views" });
  await expect(nav.getByTestId("lazy-loading")).toBeVisible();
  await expect(nav.getByTestId("find-pr-toggle")).toBeVisible();
  await expect(nav.getByTestId("settings-toggle")).toBeVisible();
  await page.keyboard.press("[");
  await expect(nav.locator(":focus")).toHaveCount(1);
  await nav.getByRole("link", { name: "All tasks" }).click();
  await expect(page.locator(".nav-content").getByTestId("lazy-loading")).toBeVisible();
  await page.setViewportSize({ width: 390, height: 844 });
  const opener = page.getByTestId("nav-open");
  await opener.focus();
  const original = await opener.elementHandle();
  release();
  await expect(page.getByTestId("unified")).toBeVisible();
  expect(await original.evaluate((button) => button === document.activeElement)).toBe(true);
  await opener.click();
  await expect(nav.getByRole("link", { name: "All tasks" })).toBeFocused();
  await nav.getByRole("link", { name: "My tasks" }).click();
  await expect(page).toHaveURL(/#\/mine$/);
});

for (const [asset, pattern] of [
  ["code", /\/assets\/ItemPanel-[\w-]+\.js$/],
  ["stylesheet", /\/assets\/panelStyles-[\w-]+\.css$/],
] as const) {
  test(`the desktop rail works when the item ${asset} fails to load`, async ({ page }) => {
    const state = readState();
    const board = await createBoard(state, "nav-load-error");
    const { item } = await createTask(state, board, "Unavailable panel");
    await authorize(page, state);
    await page.route(pattern, (route) => route.abort());
    await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
    await expect(page.getByTestId("lazy-error")).toContainText("Could not load the item");
    await page.getByTestId("left-nav").getByRole("link", { name: "Projects", exact: true }).click();
    await expect(page).toHaveURL(boardUrl(state, board, "project"));
  });
}

test("a failed tree stylesheet does not block the title editor or a styled retry", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "nav-style");
  const { item } = await createTask(state, board, "Edit without a tree");
  await authorize(page, state);
  const nav = page.getByTestId("left-nav");
  for (const sheet of [/\/assets\/LeftNav-[\w-]+\.css$/, /\/assets\/BoardPicker-[\w-]+\.css$/]) {
    await page.route(sheet, (route) => route.abort());
    await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
    await expect(nav.getByTestId("lazy-error")).toBeVisible();
    await page.getByTestId("title-edit").click();
    await expect(page.getByTestId("title-input")).toBeFocused();
    await page.getByTestId("title-input").press("Escape");
    await page.unroute(sheet);
    const retry = page.waitForResponse(sheet);
    await nav.getByTestId("lazy-retry").click();
    expect((await retry).ok()).toBe(true);
    await expect(nav.locator("#nav-boards")).toHaveCSS("overflow-y", "auto");
    await page.goto("about:blank");
  }
});

test("Next task in All tasks keeps both board sections open", async ({ page }) => {
  const state = readState();
  const first = await createBoard(state, "nav-next-first");
  const second = await createBoard(state, "nav-next-second");
  const { item: source } = await createTask(state, first, "First task", { priority: "urgent" });
  const { item: target } = await createTask(state, second, "Second task");
  await authorize(page, state);
  await page.addInitScript((boards) => {
    localStorage.setItem("board.unified.boards", JSON.stringify(boards));
  }, [source.board_id, target.board_id]);
  await page.goto(`${state.httpUrl}/#/unified`);
  await page.locator(`article.card[data-ref="${first}#${source.number}"] .card-title`).click();
  const section = (slug: string) => page.getByTestId("left-nav").locator(`[data-slug="${slug}"]`);
  await expect(section(first)).toHaveAttribute("aria-expanded", "true");
  await page.getByTestId("page-next").click();
  await expect(section(second)).toHaveAttribute("data-current", "");
  await expect(section(second)).toHaveAttribute("aria-expanded", "true");
  await expect(section(first)).toHaveAttribute("aria-expanded", "true");
});

test("a cross-board item link keeps the default board section open", async ({ page }) => {
  const state = readState();
  const first = await createBoard(state, "nav-source");
  const second = await createBoard(state, "nav-target");
  const pr = `owner/${second}#1`;
  await createTask(state, second, "Review changes", { pull_requests: [pr] });
  await openBoard(page, state, first);
  const nav = page.getByTestId("left-nav");
  const source = nav.locator(`[data-slug="${first}"]`);
  await expect(source).toHaveAttribute("aria-expanded", "true");
  await nav.getByTestId("find-pr-toggle").click();
  const field = page.getByTestId("find-pr-input");
  await field.fill(pr);
  await field.press("Enter");
  await page.getByTestId("find-pr-result").click();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-loaded", "true");
  await expect(nav.locator(`[data-slug="${second}"]`)).toHaveAttribute("aria-expanded", "true");
  await expect(source).toHaveAttribute("aria-expanded", "true");
});

test("task and project links keep navigation beside the page or in the drawer", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "nav-page");
  await authorize(page, state);
  const nav = page.getByTestId("left-nav");
  const panel = page.getByTestId("item-panel");
  const parent = nav.locator(`[data-slug="${board}"]`);
  const current = nav.locator('[aria-current="page"]');
  for (const kind of ["task", "project"] as const) {
    const create = kind === "task" ? createTask : createProjectItem;
    const { item } = await create(state, board, "Open from address");
    for (const width of [900, 390]) {
      await page.setViewportSize({ width, height: 844 });
      await page.goto(`${boardUrl(state, board, kind)}/i/${item.number}`);
      await expect(panel).toHaveAttribute("data-loaded", "true");
      if (width < 900) {
        const bar = (await page.locator("header.topbar").boundingBox())!;
        expect((await panel.boundingBox())!.y).toBe(bar.y + bar.height);
        await page.getByTestId("nav-open").click();
      }
      await expect(nav).toBeVisible();
      await expect(parent).toHaveAttribute("data-current", "");
      await expect(parent).toHaveAttribute("aria-expanded", "true");
      await expect(current).toHaveText(kind === "task" ? "Tasks" : "Projects");
      await expect(current).toBeVisible();
      if (width >= 900) {
        for (const span of [900, 1140, 1280]) {
          await page.setViewportSize({ width: span, height: 844 });
          expect((await panel.boundingBox())!.x).toBe((await nav.boundingBox())!.width);
          expect(await panel.locator(".item-body").evaluate((body) => body.scrollWidth - body.clientWidth)).toBe(0);
        }
        await page.keyboard.press("[");
        await expect(current).toBeFocused();
      }
      await nav.getByRole("button", { name: "Skip to content" }).press("Enter");
      await expect(panel).toBeFocused();
    }
  }
});

test("resize the rail and navigate boards with the rail and drawer", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const first = await createBoard(state, "nav-first");
  const second = await createBoard(state, "nav-second");
  const { item } = await createTask(state, second, "Open a task");
  await openBoard(page, state, first);
  const nav = page.getByTestId("left-nav");
  const current = nav.locator('[aria-current="page"]');
  await expect(current).toHaveText("Tasks");
  await page.keyboard.press("[");
  await expect(current).toBeFocused();
  const divider = nav.getByRole("separator", { name: "Navigation width" });
  await divider.press("ArrowRight");
  await expect(nav).toHaveCSS("width", "248px");
  await divider.press("Enter");
  await expect(nav).toHaveCSS("width", "240px");
  const board = nav.locator(`[data-testid="nav-board"][data-slug="${second}"]`);
  await expect(board).toHaveAttribute("aria-expanded", "false");
  await board.getByText("E2E nav-second", { exact: true }).click();
  await expect(board).toHaveAttribute("aria-expanded", "true");
  await expect(page).toHaveURL(boardUrl(state, first));
  await expect(board.locator("span + svg")).toBeVisible();
  await board.click();
  await expect(board).toHaveAttribute("aria-expanded", "false");
  await board.press("Space");
  await expect(board).toHaveAttribute("aria-expanded", "true");
  await expect(board).toBeFocused();
  await board.locator("xpath=ancestor::li[1]").getByRole("link", { name: "Projects" }).click();
  await expect(page).toHaveURL(new RegExp(`#/b/${second}/projects$`));
  await expect(current).toHaveText("Projects");

  await board.locator("xpath=ancestor::li[1]").getByRole("link", { name: "Tasks", exact: true }).click();
  await expect(current).toHaveText("Tasks");
  await page.setViewportSize({ width: 1440, height: 420 });
  const tree = nav.locator("#nav-boards");
  const scroll = await tree.evaluate((node) => { node.scrollTop = 45; return node.scrollTop; });
  expect(scroll).toBeGreaterThan(0);
  let reloads = 0;
  page.on("request", (request) => {
    if (/\/assets\/LeftNav-[\w-]+\.js$/.test(request.url()) ||
        (request.url().endsWith("/api/v1/rpc") && request.postDataJSON()?.method === "list_boards")) reloads++;
  });
  const stable = await tree.evaluateHandle((node) => {
    const slot = node.closest(".nav-slot")!;
    let flashed = false;
    const observer = new MutationObserver(() => { flashed = true; });
    observer.observe(slot, { attributeFilter: ["hidden"] });
    observer.observe(node.closest("nav")!, { attributeFilter: ["hidden", "class"] });
    return (done: boolean) => {
      if (done) observer.disconnect();
      return !flashed && node.isConnected && node.getClientRects().length > 0;
    };
  });
  const checkTree = async (done = false) => {
    await expect(nav).toBeVisible();
    expect(await stable.evaluate((check, finished) => check(finished), done)).toBe(true);
    expect(reloads).toBe(0);
    await expect(nav.locator(`[data-slug="${first}"]`)).toHaveAttribute("aria-expanded", "true");
    await expect(board).toHaveAttribute("aria-expanded", "true");
    expect(await tree.evaluate((node) => node.scrollTop)).toBe(scroll);
  };
  await page.locator(`article.card[data-ref="${second}#${item.number}"] .card-title`).click();
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page");
  await checkTree();
  await page.keyboard.press("Escape");
  await expect(page).toHaveURL(new RegExp(`#/b/${second}$`));
  await checkTree(true);

  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByRole("button", { name: "Open navigation" })).toBeVisible();
  await page.keyboard.press("[");
  const drawer = page.getByRole("dialog", { name: "Navigation" });
  await expect(current).toBeFocused();
  await drawer.getByTestId("inbox-toggle").click();
  await expect(page.getByTestId("inbox-panel")).toBeVisible();
  await page.keyboard.press("[");
  await expect(page.getByTestId("inbox-panel")).toHaveCount(0);
  await drawer.getByRole("button", { name: "Close navigation" }).focus();
  await page.setViewportSize({ width: 900, height: 844 });
  await expect(current).toBeFocused();
  await expect(page.locator(".nav-content[inert]")).toHaveCount(0);
  await page.setViewportSize({ width: 899, height: 844 });
  await expect(page.getByTestId("nav-open")).toBeFocused();
  await page.setViewportSize({ width: 390, height: 844 });
  await page.keyboard.press("[");
  await drawer.getByTestId("settings-toggle").click();
  await page.keyboard.press("Escape");
  await expect(drawer.getByTestId("settings-toggle")).toBeFocused();
  await drawer.getByTestId("settings-toggle").blur();
  await expect(page.locator("body")).toBeFocused();
  await page.keyboard.press("c");
  await expect(page.getByTestId("create-item")).toHaveCount(0);
  await page.keyboard.press("Tab");
  await expect(current).toBeFocused();
  await current.blur();
  await expect(page.locator("body")).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("nav-open")).toBeFocused();
  await page.getByTestId("nav-open").click();
  const alias = uniqueSlug("nav-live");
  await rpc(state, "update_board", { board: second, slug: alias });
  await expect(page).toHaveURL(boardUrl(state, alias));
  await expect(current).toHaveAttribute("href", `#/b/${alias}`);
  await current.click();
  await expect(page.getByTestId("nav-open")).toBeFocused();
  const gap = await holdBoardStream(page);
  await page.getByTestId("nav-open").click();
  await drawer.getByRole("link", { name: "All tasks" }).click();
  await expect(page).toHaveURL(/#\/unified$/);
  await expect(drawer).toHaveCount(0);
  await page.setViewportSize({ width: 1280, height: 844 });
  await expect(current).toHaveText("All tasks");
  await expect(nav).toBeVisible();
  await expect(page.getByTestId("unified")).toBeVisible();
  await expect(page.getByTestId("unified-loading")).toHaveCount(0, { timeout: 15_000 });
  const missed = uniqueSlug("nav-reset");
  await expect(nav.locator(`[data-slug="${first}"]`)).toHaveCount(1);
  await rpc(state, "update_board", { board: first, slug: missed });
  gap.end();
  await expect(nav.locator(`[data-slug="${missed}"]`)).toHaveCount(1, { timeout: 15_000 });
  await expect(nav.getByTestId("connection")).toHaveAttribute("data-state", "live", { timeout: 15_000 });
  const renamed = uniqueSlug("nav-renamed");
  await rpc(state, "update_board", { board: alias, slug: renamed, name: "New board name" });
  await expect(nav.locator(`[data-slug="${alias}"]`)).toHaveCount(0);
  const updated = nav.locator(`[data-testid="nav-board"][data-slug="${renamed}"]`);
  await expect(updated).toHaveText("New board name");
  await expect(updated.locator("xpath=ancestor::li[1]").getByRole("link", { name: "Tasks" })).toHaveAttribute("href", `#/b/${renamed}`);
  await rpc(state, "delete_board", { board: renamed });
  await expect(updated).toHaveCount(0);

  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto(`${state.httpUrl}/`);
  await page.getByTestId("nav-open").click();
  await drawer.getByRole("link", { name: "Board list" }).click();
  await expect(drawer).toHaveCount(0);
  await expect(page.getByTestId("nav-open")).toBeFocused();
});

test("a released slug opens its new board from the drawer", async ({ page }) => {
  const state = readState();
  await page.setViewportSize({ width: 390, height: 844 });
  for (const target of ["Tasks", "Settings"]) {
    const original = await createBoard(state, "nav-reuse");
    const renamed = uniqueSlug("nav-moved");
    await openBoard(page, state, original);
    await expect(page.locator(".topbar .board-slug")).toHaveText(original);
    await page.getByTestId("nav-open").click();
    await rpc(state, "update_board", { board: original, slug: renamed });
    await expect(page).toHaveURL(boardUrl(state, renamed));
    await rpc(state, "release_board_alias", { board: renamed, alias: original });
    await rpc(state, "create_board", { slug: original, name: "Replacement board" });
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    const nav = page.getByTestId("left-nav");
    const replacement = nav.locator(`[data-slug="${original}"]`);
    await expect(replacement).toHaveText("Replacement board");
    await replacement.click();
    await replacement.locator("xpath=ancestor::li[1]").getByRole("link", { name: target, exact: true }).click();
    await expect(nav).toBeHidden();
    await expect(page.locator(".nav-content[inert]")).toHaveCount(0);
    if (target === "Settings") await expect(page.getByTestId("general-slug-current")).toHaveText(original);
    else await expect(page.locator(".topbar h1")).toHaveText("Replacement board");
  }
});

test("a direct task page takes focus from a drawer opened during loading", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "nav-loading");
  const { item } = await createTask(state, board, "Open while loading");
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method === "get_board_view") await held;
    await route.fallback();
  });
  await page.setViewportSize({ width: 390, height: 844 });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  await page.getByTestId("nav-open").focus();
  await page.setViewportSize({ width: 900, height: 844 });
  await expect(page.getByTestId("left-nav").locator(":focus")).toHaveCount(1);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.getByTestId("nav-open").click();
  const nav = page.getByTestId("left-nav");
  await expect(nav.locator(":focus")).toHaveCount(1);
  release();
  const panel = page.getByTestId("item-panel");
  await expect(panel).toBeFocused();
  await expect(nav).toBeHidden();
  await expect(page.locator(".nav-content[inert], .nav-slot[aria-modal=true]")).toHaveCount(0);
  await page.keyboard.press("[");
  await expect(nav).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("nav-open")).toBeFocused();
  await expect(panel).toBeVisible();
});

test("a missing board task link still offers navigation", async ({ page }) => {
  const state = readState();
  await authorize(page, state);
  await page.goto(`${boardUrl(state, uniqueSlug("nav-missing"))}/i/1`);
  await expect(page.getByTestId("board-error")).toBeVisible();
  const nav = page.getByTestId("left-nav");
  await expect(nav).toBeVisible();
  await page.keyboard.press("[");
  await expect(nav.locator(":focus")).toHaveCount(1);
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByTestId("nav-open")).toBeVisible();
  await page.keyboard.press("[");
  await expect(nav).toBeVisible();
});

async function hostedBoard(page: Page) {
  const state = readState();
  const board = await createBoard(state, "nav-access");
  const other = await createBoard(state, "nav-stay");
  const viewer = await newAgent(state, "nav-reader", "human");
  for (const slug of [board, other]) await joinBoard(state, slug, viewer);
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await authorize(page, state, viewer);
  return { state, board, viewer, url: boardUrl(state, other) };
}

test("a rename between inventory pages keeps the page open", async ({ page }) => {
  const { state, board, url } = await hostedBoard(page);
  const { board: { id } } = await rpc(state, "get_board", { board });
  await page.goto(url);
  const nav = page.getByTestId("left-nav");
  const row = nav.locator(`[data-slug="${board}"]`);
  await expect(row).toBeVisible();
  let reloads = 0;
  let renamed = false;
  let checked = false;
  page.on("request", (request) => { if (request.isNavigationRequest()) reloads++; });
  await page.route("**/api/v1/rpc", async (route) => {
    const call = route.request().postDataJSON();
    if (call.method === "get_board" && call.params.board === id) checked = true;
    if (call.method !== "list_boards" || renamed) return route.fallback();
    if (call.params.after) {
      await rpc(state, "update_board", { board, slug: uniqueSlug("0-paged-rename") });
      renamed = true;
      return route.fallback();
    }
    const response = await route.fetch({ postData: { ...call, params: { ...call.params, limit: 1 } } });
    await route.fulfill({ response });
  });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(row).toHaveCount(0);
  await expect(nav).toBeVisible();
  expect(reloads).toBe(0);
  expect(checked).toBe(false);
});

async function expectAccessReload(page: Page, endAccess: () => Promise<unknown>, oldText: string[]) {
  await page.evaluate(() => { document.documentElement.dataset.beforeAccessReload = "true"; });
  let reloads = 0;
  const reads: string[] = [];
  const track = (request: Request) => {
    if (request.isNavigationRequest() && request.frame() === page.mainFrame()) reloads++;
    else if (reloads && request.url().endsWith("/api/v1/rpc")) reads.push(request.postDataJSON()?.method);
  };
  page.on("request", track);
  try {
    await endAccess();
    await expect.poll(() => reloads, { timeout: 15_000 }).toBe(1);
    await expect(page.locator("html")).not.toHaveAttribute("data-before-access-reload", "true");
    await expect(page.getByText("A board is no longer available to you. Reload the page to continue.", { exact: true })).toBeVisible();
    await expect(page.getByRole("button")).toHaveCount(0);
    for (const text of oldText) await expect(page.getByText(text, { exact: true })).toHaveCount(0);
    expect(await page.evaluate(async (texts) => ({
      localKeys: Object.keys(localStorage).filter((key) => key !== "board.token" && key !== "board.nav.sections.v1"),
      sessionKeys: Object.keys(sessionStorage),
      content: [...Object.values(localStorage), ...Object.values(sessionStorage)].some((value) => texts.some((text) => value.includes(text))),
      caches: await caches.keys(),
    }), oldText)).toEqual({ localKeys: [], sessionKeys: ["boardAccessEnd"], content: false, caches: [] });
    expect(reads).toEqual([]);
    expect(reloads).toBe(1);
  } finally {
    page.off("request", track);
  }
}

async function holdAccessRead(page: Page, param: "after" | "waiting_on", value: string) {
  const matches = (request: Request) => {
    if (!request.url().endsWith("/api/v1/rpc")) return false;
    const call = request.postDataJSON();
    return call.method === "find_items" && call.params[param] === value;
  };
  await page.route("**/api/v1/rpc", (route) => matches(route.request()) ? page.waitForEvent("close") : route.fallback());
  return { pending: page.waitForRequest(matches) };
}

test("access loss before the tree loads reloads the page and stops Find PR paging", async ({ page }) => {
  const { state, board, viewer, url } = await hostedBoard(page);
  const pr = `owner/${board}#1`;
  const { item } = await createTask(state, board, "Search result", { pull_requests: [pr] });
  await page.addInitScript((id) => localStorage.setItem("board.nav.sections.v1", JSON.stringify({ expandedIds: [id] })), item.board_id);
  await page.route(/\/assets\/LeftNav-[\w-]+\.js$/, () => page.waitForEvent("close"));
  await page.route("**/api/v1/rpc", async (route) => {
    const call = route.request().postDataJSON();
    if (call.method !== "find_items" || call.params.pull_request !== pr) return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    json.result.next = "more";
    await route.fulfill({ response, json });
  });
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await expect(page.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live");
  const find = page.getByTestId("find-pr-toggle");
  const field = page.getByTestId("find-pr-input");
  const result = page.getByTestId("find-pr-result");
  await find.click();
  await field.fill(pr);
  await field.press("Enter");
  await expect(result).toContainText("Search result");
  await expect(page.locator("#nav-boards")).toHaveCount(0);
  const { pending } = await holdAccessRead(page, "after", "more");
  await page.getByTestId("find-pr-more").click();
  const request = await pending;
  expect(request.failure()).toBeNull();
  await expectAccessReload(page, () => rpc(state, "remove_member", { board, agent: viewer.agent.id }), ["Search result", pr]);
  await expect.poll(() => request.failure()).not.toBeNull();
  await expect(result).toHaveCount(0);
  await expect(field).toHaveCount(0);
  await page.reload({ waitUntil: "domcontentloaded" });
  await find.click();
  await expect(field).toHaveValue("");
  await expect(result).toHaveCount(0);
});

test("access end during a Waiting read reloads the page and removes the list, count and draft", async ({ page }) => {
  const { state, board, viewer, url } = await hostedBoard(page);
  const { item } = await createTask(state, board, "Waiting result");
  await rpc(state, "set_waiting", {
    item: `${board}#${item.number}`, agent: viewer.agent.name, question: "Ready?",
    questions: [{ id: "ready", header: "Readiness", question: "Ready?" }],
  });
  await page.goto(url);
  await expect(page.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live");
  const toggle = page.getByTestId("waiting-toggle");
  await expect(toggle).toHaveAttribute("data-count", "1");
  await page.getByTestId("waiting-link").click();
  const pane = page.getByTestId("waiting-pane");
  const draft = pane.getByTestId("question-freeform-text");
  await draft.fill("Draft waiting answer");
  let answers = 0;
  page.on("request", (request) => {
    if (request.url().endsWith("/api/v1/rpc") && request.postDataJSON()?.method === "answer_wait") answers++;
  });
  const { pending } = await holdAccessRead(page, "waiting_on", viewer.agent.id);
  await toggle.click();
  const request = await pending;
  expect(request.failure()).toBeNull();
  const row = page.getByTestId("waiting-entry");
  await expect(row).toContainText("Waiting result");
  await expectAccessReload(page, () => rpc(state, "remove_member", { board, agent: viewer.agent.id }), ["Waiting result", "Ready?", "Draft waiting answer"]);
  await expect.poll(() => request.failure()).not.toBeNull();
  await expect(toggle).toHaveCount(0);
  await expect(page.getByTestId("waiting-count")).toHaveCount(0);
  await expect(row).toHaveCount(0);
  await expect(pane).toHaveCount(0);
  expect(answers).toBe(0);
  const waitingUrl = page.url();
  const notice = page.getByText("A board is no longer available to you. Reload the page to continue.", { exact: true });
  await page.goBack();
  await expect(page).toHaveURL(url);
  await expect(notice).toBeVisible();
  await page.goForward();
  await expect(page).toHaveURL(waitingUrl);
  await expect(notice).toBeVisible();
});

test("access loss reloads an open task and removes old Find PR results and navigation data", async ({ page }) => {
  test.setTimeout(60_000);
  const state = readState();
  const board = await createBoard(state, "nav-grant");
  const other = await createBoard(state, "nav-other");
  const early = await createBoard(state, "nav-early");
  const revoked = await createBoard(state, "nav-revoked");
  const viewer = await newAgent(state, "nav-viewer", "human");
  for (const slug of [board, other, early, revoked]) await joinBoard(state, slug, viewer);
  const pr = `owner/${board}#1`;
  await createTask(state, board, "Restricted task", { pull_requests: [pr] });
  for (const slug of [early, revoked]) await createTask(state, slug, "Private result", { pull_requests: [`owner/${slug}#1`] });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  let release!: () => void;
  const firstInbox = new Promise<void>((resolve) => { release = resolve; });
  const excluded = new Set<string>();
  let inventoryReads = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const { method } = route.request().postDataJSON();
    if (method === "list_inbox") await firstInbox;
    if (method !== "list_boards" || !excluded.size) return route.fallback();
    inventoryReads++;
    const response = await route.fetch();
    const json = await response.json();
    json.result.items = json.result.items.filter((entry: { slug: string }) => !excluded.has(entry.slug));
    await route.fulfill({ response, json });
  });
  let now = Date.now();
  await page.clock.setFixedTime(now);
  const continueToBoards = async () => {
    now += 60_001;
    await page.clock.setFixedTime(now);
    await page.evaluate(() => history.replaceState(history.state, "", "#/"));
    await page.reload();
    await expect(page.locator(".picker")).toBeVisible();
  };
  await openBoard(page, state, board, viewer);
  const nav = page.getByTestId("left-nav");
  const cached = nav.locator(`[data-slug="${other}"]`);
  const find = page.getByTestId("find-pr-toggle");
  const field = page.getByTestId("find-pr-input");
  const result = page.getByTestId("find-pr-result");
  for (const slug of [early, revoked]) {
    const removed = nav.locator(`[data-slug="${slug}"]`);
    await expect(removed).toBeVisible();
    await find.click();
    await field.fill(`owner/${slug}#1`);
    await field.press("Enter");
    await expect(result).toContainText("Private result");
    await expect(result).toBeVisible();
    excluded.add(slug);
    const remove = () => rpc(state, "remove_member", { board: slug, agent: viewer.agent.id });
    if (slug === early) {
      await remove();
      release();
    } else {
      await expectAccessReload(page, remove, ["Private result", `owner/${slug}#1`]);
      await expect(removed).toHaveCount(0);
      await expect(result).toHaveCount(0);
      await continueToBoards();
      await page.goto(boardUrl(state, board));
    }
    await expect(page.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live");
    await expect(removed).toHaveCount(0);
    await expect(result).toHaveCount(0);
    await expect(find).toHaveAttribute("aria-expanded", "false");
    await find.click();
    await expect(field).toHaveValue("");
    await page.keyboard.press("Escape");
  }
  await expect(cached).toBeVisible();
  excluded.add(other);
  await page.getByRole("link", { name: "Board list" }).click();
  const picker = page.locator(".picker");
  const link = picker.locator(`[data-slug="${board}"]`);
  await expect(link).toBeVisible();
  await expect(picker.locator(`[data-slug="${other}"]`)).toHaveCount(0);
  await expect(cached).toHaveCount(0);
  await link.focus();
  await rpc(state, "update_board", { board, name: "Updated picker name" });
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await expect(link).toContainText("Updated picker name");
  await expect(link).toBeFocused();
  const gap = await holdBoardStream(page);
  await link.click();
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible();
  await find.click();
  await field.fill(pr);
  await field.press("Enter");
  await expect(result).toBeVisible();
  const beforeOpen = inventoryReads;
  await result.click();
  const panel = page.getByTestId("item-panel");
  await expect(panel).toHaveAttribute("data-loaded", "true");
  await expect(panel.getByTestId("item-title")).toHaveText("Restricted task");
  await expect(nav).toBeVisible();
  expect(inventoryReads).toBe(beforeOpen);
  await page.route("**/api/v1/rpc", (route) => route.request().postDataJSON()?.method === "get_board_view"
    ? route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board unavailable", retryable: false } } })
    : route.fallback());
  await expectAccessReload(page, async () => gap.end(), ["Restricted task", pr, "Private result"]);
  await expect(panel).toHaveCount(0);
  await expect(result).toHaveCount(0);
  excluded.add(board);
  await continueToBoards();
  await expect(nav).toBeVisible();
  await find.click();
  await expect(field).toHaveValue("");
  await expect(result).toHaveCount(0);
  await page.keyboard.press("Escape");
  await page.setViewportSize({ width: 390, height: 844 });
  await expect(page.getByTestId("nav-open")).toBeVisible();
  await page.keyboard.press("[");
  await expect(nav).toBeVisible();
});

test("My tasks opens an owned task on another board and returns to the same scope", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const state = readState();
  const first = await createBoard(state, "nav-start");
  const second = await createBoard(state, "nav-mine");
  const other = await createTask(state, second, "Unassigned task", { priority: "urgent" });
  const { item } = await createTask(state, second, "My task", { owner: state.agent.name, priority: "high" });
  await openBoard(page, state, first);
  const nav = page.getByTestId("left-nav");
  const mine = nav.getByRole("link", { name: "My tasks" });
  await mine.click();
  await expect(page).toHaveURL(/#\/mine$/);
  await page.getByTestId("board-filter-toggle").click();
  await page.locator(`[data-testid="board-filter-menu"] [data-board="${second}"]`).click();
  await page.keyboard.press("Escape");
  const card = page.locator(`article.card[data-ref="${second}#${item.number}"]`);
  await expect(card).toBeVisible();
  await expect(page.locator(`article.card[data-ref="${second}#${other.item.number}"]`)).toHaveCount(0);
  await page.getByTestId("priority-filter").selectOption("urgent");
  await expect(card).toHaveCount(0);
  await page.getByTestId("clear-filters").click();
  await expect(page.getByTestId("unified")).toHaveAttribute("data-boards", "1");
  await card.locator(".card-title").click();
  await expect(page).toHaveURL(new RegExp(`#/mine/b/${second}/i/${item.number}$`));
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page");
  await expect(nav).toBeVisible();
  await expect(nav.locator(`[data-slug="${second}"]`)).toHaveAttribute("data-current", "");
  await expect(nav.locator('[aria-current="page"]')).toHaveText("Tasks");
  await page.keyboard.press("Escape");
  await expect(page).toHaveURL(/#\/mine$/);
  await expect(mine).toHaveAttribute("aria-current", "page");
  await expect(card).toBeVisible();
});
