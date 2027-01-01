import { type Locator, type Page, type Request } from "@playwright/test";
import { expectQuiet, flagsArrived, installBackstop, quietRoutes, test, expect } from "../backstop";
import { randomBytes } from "node:crypto";
import { createSocket } from "node:dgram";
import { createServer, request as forward, type Server } from "node:http";
import { pickItemAction, authorize, boardUrl, createBoard, createProjectItem, createTask, frames, gate2Form, gateForm, gateTitle, holdBoardStream, joinBoard, newAgent, openBoard, openFeedGroups, readState, rpc, seededBody, uniqueSlug, upload } from "../helpers";
import { Shown } from "../inject";
import { PROTOCOL, adminRpc, registerAgent } from "../rpc";

test("shows the unauthorized view without a token and after a rejected token", async ({ browser }) => {
  const state = readState();
  const contextWithoutToken = await browser.newContext();
  const noTokenPage = await contextWithoutToken.newPage();
  await noTokenPage.goto(`${state.httpUrl}/`);
  await expect(noTokenPage.locator('[data-testid="unauthorized"]')).toContainText("Run board web --as <your human agent> for a new link.");
  await contextWithoutToken.close();

  const contextWithWrongToken = await browser.newContext();
  const wrongTokenPage = await contextWithWrongToken.newPage();
  await wrongTokenPage.goto(`${state.httpUrl}/#token=wrong`);
  await expect(wrongTokenPage.locator('[data-testid="unauthorized"]')).toContainText("Run board web --as <your human agent> for a new link.");
  await contextWithWrongToken.close();
});

test("serves security and cache headers and loads without CSP violations", async ({ page, request }) => {
  const state = readState();
  const index = await request.get(`${state.httpUrl}/`);
  expect(index.status()).toBe(200);
  const headers = index.headers();
  expect(headers["content-security-policy"]).toContain("default-src 'self'");
  expect(headers["content-security-policy"]).toContain("frame-ancestors 'none'");
  // Attachment previews only: `blob:` images, nothing else widened.
  expect(headers["content-security-policy"]).toContain("img-src 'self' blob:");
  expect(headers["content-security-policy"]).not.toMatch(/data:|\*|unsafe-/);
  expect(headers["x-frame-options"]).toBe("DENY");
  expect(headers["referrer-policy"]).toBe("no-referrer");
  expect(headers["cache-control"]).toBe("no-cache");

  const html = await index.text();
  const assetPath = html.match(/(?:src|href)=["']([^"']*\/assets\/[^"']+\.js)["']/)?.[1];
  expect(assetPath, "HTML should reference a bundled JavaScript asset").toBeTruthy();
  // An immutable asset's name carries a content hash: the build writes 7 characters, the minimum it
  // allows for this number of chunks (a build that needs a longer hash fails).
  expect(assetPath).toMatch(/-[\w-]{7,}\.js$/);
  const assetUrl = new URL(assetPath!, state.httpUrl).toString();
  const asset = await request.get(assetUrl);
  expect(asset.status()).toBe(200);
  expect(asset.headers()["cache-control"]).toContain("immutable");
  const etag = asset.headers().etag;
  expect(etag).toBeTruthy();
  const cachedAsset = await request.get(assetUrl, { headers: { "If-None-Match": etag! } });
  expect(cachedAsset.status()).toBe(304);

  const cspMessages: string[] = [];
  const pageErrors: string[] = [];
  page.on("console", (message) => {
    if (/Content Security Policy/i.test(message.text())) cspMessages.push(message.text());
  });
  page.on("pageerror", (error) => pageErrors.push(error.message));
  const board = await createBoard(state, "csp");
  await openBoard(page, state, board);
  expect(cspMessages).toEqual([]);
  expect(pageErrors).toEqual([]);
});

test("board appearance uses only local drawings and validated hex colors", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "appearance-validation");
  let appearance: { icon?: string; color?: string } = {};
  await page.route("**/api/v1/rpc", async (route) => {
    const method = route.request().postDataJSON()?.method;
    if (method !== "get_board_view" && method !== "list_boards") return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    if (method === "list_boards") {
      json.result.items = json.result.items.filter((entry: { slug: string }) => entry.slug === board);
      Object.assign(json.result.items[0], appearance);
    } else Object.assign(json.result.board, appearance);
    await route.fulfill({ response, json });
  });
  const requests: string[] = [];
  page.on("request", (request) => {
    if (/entityDrawings|appearance-probe/.test(request.url())) requests.push(request.url());
  });
  await openBoard(page, state, board);
  const glyph = page.locator("h1 .entity-icon");
  const navGlyph = page.locator(`[data-testid="nav-board"][data-slug="${board}"] .entity-icon`);
  const path = glyph.locator("path");
  await expect(path).toBeAttached();
  const fallback = await path.getAttribute("d");
  const preset = await glyph.getAttribute("style");
  for (const invalid of [
    { icon: "constructor", color: "url(/appearance-probe)" },
    { icon: '<path d="appearance-probe"/>', color: "#12345600" },
    { icon: "future-icon", color: "#fff; fill: url(/appearance-probe)" },
  ]) {
    appearance = invalid;
    await page.reload();
    await expect(path).toHaveAttribute("d", fallback!);
    await expect(glyph).toHaveAttribute("style", preset!);
    await expect(glyph.locator("*")).toHaveCount(1);
    await expect(navGlyph.locator("path")).toHaveAttribute("d", fallback!);
    await expect(navGlyph).toHaveAttribute("style", preset!);
  }
  expect(requests).toEqual([]);
});

test("confirmed board access loss reloads and removes the board identity", async ({ page }) => {
  const state = readState();
  const name = "Board before access ends";
  const board = await createBoard(state, "appearance-access", { name });
  const viewer = await newAgent(state, "appearance-reader", "human");
  await joinBoard(state, board, viewer);
  const { item } = await createTask(state, board, "Item before access ends");
  await rpc(state, "update_board", { board, icon: "rocket", color: "#12ab34" });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await openBoard(page, state, board, viewer);
  const glyph = page.locator("h1 .entity-icon");
  const rowGlyph = page.locator(`[data-testid="nav-board"][data-slug="${board}"] .entity-icon`);
  await expect(page.getByRole("heading", { name, exact: true })).toBeVisible();
  await expect(glyph).toHaveAttribute("style", /#12ab34/);
  await expect(glyph.locator("path")).toHaveCount(4);
  await expect(rowGlyph).toHaveAttribute("style", /#12ab34/);
  await expect(page.getByTestId("inbox-toggle")).toHaveAttribute("data-stream", "live");
  await page.locator(`article.card[data-ref="${board}#${item.number}"]`).click();
  await page.getByTestId("item-panel").getByTestId("labels-edit").click();
  await expect(page.getByTestId("labels-menu")).toBeVisible();

  const reload = page.waitForRequest((request) => request.isNavigationRequest() &&
    request.frame() === page.mainFrame());
  await rpc(state, "remove_member", { board, agent: viewer.agent.id });
  await reload;
  await expect(page.getByRole("alert")).toHaveText("A board is no longer available to you. Reload the page to continue.");
  expect(await page.evaluate(() => performance.getEntriesByType("navigation")
    .map((entry) => (entry as PerformanceNavigationTiming).type))).toEqual(["reload"]);
  await expect(page.getByText(name, { exact: true })).toHaveCount(0);
  await expect(page.getByTestId("labels-menu")).toHaveCount(0);
  await expect(page.locator(".entity-icon")).toHaveCount(0);
  await expect(page.locator('[style*="#12ab34"]')).toHaveCount(0);
});

test("an inbox overflow checks the board named in a project activity link", async ({ page }) => {
  const state = readState();
  const source = await createBoard(state, "activity-source");
  const target = await createBoard(state, "activity-target");
  const { item: project } = await createProjectItem(state, source, "Project");
  const { item: task } = await createTask(state, source, "Moved task", { project: project.id });
  await rpc(state, "move_item_board", { item: task.id, to_board: target });
  const { items } = await rpc(state, "activity", { board: source });
  const move = items.find((event: { kind: string; item?: string }) => event.kind === "item_board_changed" && event.item === task.id);
  expect(move).toBeDefined();
  const moved = move.data.item;
  let checks = 0;
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "get_board" && params.board === moved.board_id) {
      checks += 1;
      return route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board not found" } } });
    }
    if (method !== "list_boards" && !(method === "activity" && params.project === project.id)) return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    if (method === "list_boards") json.result.items = json.result.items.filter((board: { slug: string }) => board.slug === source);
    else json.result.items.unshift(move);
    await route.fulfill({ response, json });
  });
  let sendOverflow!: () => void;
  const overflow = new Promise<void>((resolve) => { sendOverflow = resolve; });
  await page.route("**/api/v1/inbox/events*", async (route) => {
    const [store, seq] = route.request().headers()["last-event-id"].split(".");
    await overflow;
    const event = { cursor: `${store}.${Number(seq) + 1}.00000001`, seq: Number(seq) + 1, at: 1,
      kind: "message_received", data: { message: { id: uniqueSlug("digest"), created_at: 1, topic: "overflow" } } };
    await route.fulfill({ contentType: "text/event-stream", body: `id: ${event.cursor}\nevent: ${event.kind}\ndata: ${JSON.stringify(event)}\n\n` });
  }, { times: 1 });
  await authorize(page, state);
  try {
    await page.goto(`${boardUrl(state, source, "project")}/i/${project.number}/activity`);
    const link = page.getByTestId("project-activity").getByRole("link", { name: `${target}#${moved.number} ${task.title}` }).first();
    await expect(link).toBeVisible();
    sendOverflow();
    await expect.poll(() => checks).toBe(1);
    await expect(page.getByRole("alert")).toHaveText("A board is no longer available to you. Reload the page to continue.");
    await expect(link).toHaveCount(0);
  } finally {
    sendOverflow();
  }
});

test("boardd serves the drawing license notices", async ({ request }) => {
  const { httpUrl } = readState();
  const notice = await request.get(`${httpUrl}/LICENSE-LUCIDE.txt`);
  expect(notice.ok()).toBe(true);
  expect(notice.headers()["content-type"]).toContain("text/plain");
  const text = await notice.text();
  expect(text).toContain("Lucide Static 0.468.0");
  expect(text).toContain("ISC License");
  expect(text).toContain("The MIT License (MIT)");
});

// An access link to this daemon (its origin, or a host
// it answers for on its port: `127.0.0.1`, `localhost`, `[::1]`; `token=` in
// the fragment or the query) in anything an agent writes would sign whoever
// clicks it in as that agent. It is never a link, and its token is never on
// the page: a labelled link shows its label, an autolink or a bare URL its
// destination with the token value replaced by `…`; relative forms (`/#token=`,
// `#/b/x&token=`) too. Other origins stay links.
// The token values are fake, and checked as booleans only.
const SECRET = "fake-value-123";
/** A fake token body in `board`'s own format (52 base32 characters). */
const BOARD_TAIL = "e6".repeat(26);

test("CSV shows only source for hidden values within fields or across boundaries", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "csv-boundaries");
  await createTask(state, board, "Read the export");
  const half = BOARD_TAIL.slice(0, 26);
  const cases = {
    field: `"bat_${BOARD_TAIL}"`,
    cells: `"bat_${half}","${half}"`,
    rows: `"bat_${half} "\n" ${half}"`,
    link: `${state.httpUrl}/#token=${SECRET}`,
  };
  for (const [name, text] of Object.entries(cases)) {
    await upload(state, { item: `${board}#1`, name: `${name}.csv`, type: "text/csv" }, Buffer.from(text));
  }
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const body = page.getByTestId("preview-body");
  const reason = "Shown as source, because this file contains a hidden value.";
  for (const name of Object.keys(cases)) {
    await page.getByTestId("attachment-open").filter({ hasText: `${name}.csv` }).click();
    await expect(body).toHaveAccessibleName(`${name}.csv`);
    await expect(body.getByRole("status")).toHaveText(reason);
    const button = body.getByRole("button", { name: "Table" });
    await expect(button).toBeDisabled();
    await expect(button).toHaveAccessibleDescription(reason);
    await expect(body.getByTestId("preview-text")).toBeVisible();
    await expect(body.locator("table, input")).toHaveCount(0);
    expect(await tokenOnPage(page, [SECRET, BOARD_TAIL])).toEqual({ text: false, html: false, values: false, copied: false });
  }
});

test("CSV cells and source are inert and redact tokens before display and copy", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "csv-text");
  await createTask(state, board, "Read the export");
  const markup = "<img src=/csv-probe>";
  const formula = '=HYPERLINK("/csv-probe")';
  const source = `${markup},value\n"${formula.replaceAll('"', '""')}",1\n"${state.httpUrl}/#token=…",Adjacent\nhttps://example.org/csv-probe,2\n3,${"target".repeat(9)}&copy;`;
  await upload(state, { item: `${board}#1`, name: "data.csv", type: "text/csv" }, Buffer.from(source));
  await upload(state, { item: `${board}#1`, name: "private.csv", type: "text/csv" },
    Buffer.from(`Value\n${state.httpUrl}/#token=${SECRET}\nbat_${BOARD_TAIL}`));
  let release!: () => void;
  const held = new Promise<void>(resolve => { release = resolve; });
  await page.route("**/assets/tokenEntities-*.js", async route => { await held; await route.continue(); });
  let requests = 0;
  page.on("request", request => { if (request.url().includes("csv-probe")) requests++; });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await page.getByTestId("attachment-open").filter({ hasText: "data.csv" }).click();
  const body = page.getByTestId("preview-body");
  await expect(body.getByRole("button", { name: "Table" })).toBeDisabled();
  await expect(body.locator("table")).toHaveCount(0);
  release();
  await showsText(body.locator("th"), [markup, "value"], "equals", "literal CSV header");
  await showsText(body.locator("td"), formula, "contains", "literal CSV formula");
  await showsText(body.locator("td"), "Adjacent", "contains", "URL scanning stops at the field boundary");
  const safe = async () => {
    await expect(body.locator("img, a, iframe, script")).toHaveCount(0);
    expect(requests).toBe(0);
  };
  await safe();
  await body.getByRole("button", { name: "Source" }).click();
  await showsText(body.getByTestId("preview-text"), markup, "contains", "literal CSV source");
  await safe();
  await page.getByTestId("attachment-open").filter({ hasText: "private.csv" }).click();
  await expect(body).toHaveAccessibleName("private.csv");
  await expect(body.getByRole("button", { name: "Table" })).toBeDisabled();
  await showsText(body.getByTestId("preview-text"), `Value\n${state.httpUrl}/#token=…\nbat_…`, "equals", "masked CSV values");
  expect(await tokenOnPage(page, [SECRET, BOARD_TAIL])).toEqual({ text: false, html: false, values: false, copied: false });
});

/**
 * Waits until `locator` shows `expected` (contained in its text, or each of
 * its matches' texts equal to `expected`), asserting a boolean only: a
 * failure prints the label, never the page's text, which may hold the
 * secret if redaction failed (PR #90's gate, P2-8).
 */
async function showsText(locator: Locator, expected: string | string[], mode: "contains" | "equals", label: string): Promise<void> {
  await expect
    .poll(
      async () => {
        const texts = await locator.allInnerTexts();
        if (mode === "contains") return texts.some((t) => t.includes(expected as string));
        const want = Array.isArray(expected) ? expected : [expected];
        return texts.length === want.length && texts.every((t, k) => t.trim() === want[k]);
      },
      { message: label },
    )
    .toBe(true);
}

/**
 * Whether any of `secrets` (by default the fake token) is anywhere on the
 * page: its text, its markup (every attribute included), the value of any
 * form control or option, or what a copy of the whole page writes. The copy
 * is a dispatched `copy` event, never the system clipboard:
 * when the page's handler steps in (`defaultPrevented`) it is the text the
 * handler wrote to `clipboardData`, otherwise the browser's default copy,
 * the selection's text.
 */
async function tokenOnPage(page: Page, secrets: readonly string[] = [SECRET]): Promise<{ text: boolean; html: boolean; values: boolean; copied: boolean }> {
  return page.evaluate((list) => {
    const any = (value: string): boolean => list.some((secret) => value.includes(secret));
    const values = [...document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement | HTMLOptionElement>("input, textarea, select, option")].map((el) => el.value);
    (document.activeElement as HTMLElement | null)?.blur?.();
    const selection = getSelection();
    selection?.selectAllChildren(document.body);
    const data = new DataTransfer();
    const copy = new ClipboardEvent("copy", { clipboardData: data, bubbles: true, cancelable: true });
    document.body.dispatchEvent(copy);
    const copied = copy.defaultPrevented ? data.getData("text/plain") : (selection?.toString() ?? "");
    selection?.removeAllRanges();
    return { text: any(document.body.innerText), html: any(document.documentElement.outerHTML), values: values.some(any), copied: any(copied) };
  }, secrets);
}

test("access links to this daemon in descriptions, comments, item links, history and attachment previews show no token; other origins stay links", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-links");
  const origin = new URL(state.httpUrl);
  const loopback = `http://localhost:${origin.port}`;
  const forms = [
    `[sign in](${state.httpUrl}/#token=${SECRET})`,
    "",
    `<${loopback}/#/b/${board}&token=${SECRET}>`,
    "",
    `see ${state.httpUrl}/?token=${SECRET} now`,
    "",
    `[v6](http://[::1]:${origin.port}/#%74oken=${SECRET})`,
  ];
  const description = [
    ...forms,
    "",
    `[root](/#token=${SECRET}) and see #/b/${board}&token=${SECRET} now`,
    "",
    "[elsewhere](https://example.com/#token=fake-elsewhere)",
  ].join("\n");
  const created = await rpc(state, "create_item", {
    board,
    kind: "task",
    title: "Token links",
    description,
    links: [{ kind: "url", target: `${state.httpUrl}/#/b/${board}&token=${SECRET}`, title: "board link" }],
  });
  const item = `${board}#${created.item.number}`;
  // An untitled one shows its redacted target; adding it writes a history row too.
  await rpc(state, "update_item", { item, add_links: [{ kind: "url", target: `${state.httpUrl}/#/b/${board}&amp;token=${SECRET}` }] });
  await rpc(state, "add_comment", { item, body: `[here](${state.httpUrl}/#token=${SECRET}) or [there](https://example.org/x), and ${loopback}/#token=${SECRET}` });
  await upload(state, { item, name: "plan.md", type: "text/markdown" }, Buffer.from(["# Plan", "", ...forms].join("\n")));
  await upload(state, { item, name: "notes.txt", type: "text/plain" }, Buffer.from(`sign in: ${state.httpUrl}/#token=${SECRET}\n`));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="item-link"]')).toHaveCount(2);
  await expect(panel.locator('[data-testid="history-entry"]').filter({ hasText: "links" }).first()).toBeVisible();

  // No anchor anywhere on the page sends a token to this daemon.
  const toDaemon = await page.locator("a[href]").evaluateAll(
    (anchors, port) =>
      anchors.filter((a) => {
        const url = new URL(a.getAttribute("href") ?? "", location.href);
        const local = url.origin === location.origin || (["127.0.0.1", "localhost", "[::1]"].includes(url.hostname) && url.port === port);
        return local && /(?:^[#?]|[&?])token=/i.test(url.hash + url.search);
      }).length,
    origin.port,
  );
  expect(toDaemon).toBe(0);
  // The token is nowhere: not in text, markup or a copy.
  expect(await tokenOnPage(page)).toEqual({ text: false, html: false, values: false, copied: false });
  // The author's label, or the redacted destination, marked.
  const rendered = panel.locator('[data-testid="item-description"]');
  await showsText(rendered.locator(".unlinked").first(), "sign in", "equals", "description: a labelled link shows its label");
  await expect(rendered.locator(".unlinked").first()).toHaveAttribute("title", "Sign-in link removed");
  await showsText(rendered, `${loopback}/#/b/${board}&token=…`, "contains", "description: an autolink shows its redacted destination");
  await showsText(rendered, `see ${state.httpUrl}/?token=… now`, "contains", "description: a bare query-token URL is redacted");
  await showsText(rendered, `[v6](http://[::1]:${origin.port}/#%74oken=…`, "contains", "description: an IPv6 destination kept as text is redacted");
  // Relative forms resolve against this page: the label, or the redacted reference.
  await expect(rendered.locator(".unlinked", { hasText: "root" })).toHaveCount(1);
  await showsText(rendered, `see #/b/${board}&token=… now`, "contains", "description: a bare relative reference is redacted");
  await showsText(panel.locator('[data-testid="link-text"]'), ["board link", `${state.httpUrl}/#/b/${board}&amp;token=…`], "equals", "link chips: titled and untitled");
  await showsText(panel.locator('[data-testid="comment-body"] .unlinked'), ["here", `${loopback}/#token=…`], "equals", "comment: label and redacted autolink");
  // Other origins are still links.
  await expect(rendered.locator('a[href="https://example.com/#token=fake-elsewhere"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="comment-body"] a[href="https://example.org/x"]')).toHaveCount(1);

  // A Markdown attachment's preview: the same rules.
  await page.locator('[data-testid="attachment-open"]', { hasText: "plan.md" }).click();
  const preview = page.locator('[data-testid="attachment-preview"] [data-testid="preview-markdown"]');
  await expect(preview.locator("h3")).toHaveText("Plan");
  await showsText(preview.locator(".unlinked").first(), "sign in", "equals", "Markdown preview: a labelled link shows its label");
  await showsText(preview, `see ${state.httpUrl}/?token=… now`, "contains", "Markdown preview: a bare URL is redacted");
  expect(await tokenOnPage(page)).toEqual({ text: false, html: false, values: false, copied: false });
  // Its raw view, and a plain-text attachment, are text too (PR #90 review run 3).
  await page.locator('[data-testid="preview-raw"]').click();
  await showsText(page.locator('[data-testid="attachment-preview"] [data-testid="preview-text"]'), "# Plan", "contains", "raw Markdown preview shows its text");
  expect(await tokenOnPage(page), "raw Markdown").toEqual({ text: false, html: false, values: false, copied: false });
  await page.keyboard.press("Escape");
  await page.locator('[data-testid="attachment-open"]', { hasText: "notes.txt" }).click();
  await showsText(page.locator('[data-testid="attachment-preview"] [data-testid="preview-text"]'), "sign in:", "contains", "plain-text preview shows its text");
  expect(await tokenOnPage(page), "plain text").toEqual({ text: false, html: false, values: false, copied: false });
});

// Plain-text surfaces show no token either (PR #90 review run 1): a link
// chip's title, a quoted relative link in a comment, a wait question (the
// card's waiting chip label, the waiting list, the item's banner), the board
// activity panel's comment and question excerpts.
test("access links in link titles, activity excerpts and wait questions show no token", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-plain");
  const asker = await newAgent(state, "token-plain-asker");
  await rpc(state, "join_board", { board }, asker);
  // boardd refuses a token in caller text: it stores a seed, and the page gets the token.
  const shown = new Shown();
  const created = await rpc(state, "create_item", {
    board,
    kind: "task",
    title: "Plain surfaces",
    links: [
      { kind: "url", target: "https://example.com/doc", title: `${state.httpUrl}/#token=${SECRET}` },
      // Another site's URL holding a board-format token: never a link, so no href holds it (PR #90 review run 4).
      { kind: "url", target: `https://ci.example.com/hook?auth=${shown.seed(`bat_${BOARD_TAIL}`)}` },
    ],
  });
  const item = `${board}#${created.item.number}`;
  await rpc(state, "add_comment", { item, body: `Open "/#token=${SECRET}" or '${state.httpUrl}/#token=${SECRET}'` });
  await rpc(state, "set_waiting", { item, agent: state.agent.name, question: `Sign in at ${state.httpUrl}/#token=${SECRET} first?` }, asker);
  // A custom field's value: its chip and the history's field row (PR #90 review run 2).
  await rpc(state, "update_item", { item, set_fields: { signin: `${state.httpUrl}/#token=${SECRET}` } });
  await shown.install(page);
  await openBoard(page, state, board);
  await expect(page.locator('[data-testid="waiting-chip"]')).toHaveCount(1);
  expect(await tokenOnPage(page), "board view").toEqual({ text: false, html: false, values: false, copied: false });
  await page.locator('[data-testid="activity-toggle"]').click();
  await expect(page.locator('[data-testid="activity-comment"]').first()).toBeVisible();
  await expect(page.locator('[data-testid="activity-question"]').first()).toBeVisible();
  expect(await tokenOnPage(page), "activity panel").toEqual({ text: false, html: false, values: false, copied: false });
  await page.locator('[data-testid="activity-toggle"]').click();
  await page.locator('[data-testid="waiting-toggle"]').click();
  await expect(page.locator('[data-testid="waiting-question"]').first()).toBeVisible();
  expect(await tokenOnPage(page), "waiting list").toEqual({ text: false, html: false, values: false, copied: false });
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await showsText(panel.locator('[data-testid="link-anchor"]'), `${state.httpUrl}/#token=…`, "equals", "external link chip titled with an access link");
  expect(await tokenOnPage(page), "item panel").toEqual({ text: false, html: false, values: false, copied: false });
  expect(await page.evaluate((tail) => document.documentElement.outerHTML.includes(tail), BOARD_TAIL), "a board token in a chip's href").toBe(false);
});

// An inbox message body is plain text (never Markdown), and shows no token
// either: a sign-in link to this daemon is redacted there too, its sentence's
// punctuation kept (PR #90 independent test run).
test("an access link in an inbox message body shows no token", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "inbox-token", "human");
  const sender = await newAgent(state, "inbox-token-sender");
  const board = await createBoard(state, "inbox-token");
  const body = `Sign in here: ${state.httpUrl}/#token=${SECRET}. Or http://[::1]:${new URL(state.httpUrl).port}/#token=${SECRET}.`;
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: "A link", body }, sender);
  await openBoard(page, state, board, reader);
  await page.locator('[data-testid="inbox-toggle"]').click();
  await page.locator('[data-testid="inbox-item"]').first().click();
  const shown = page.locator('[data-testid="message-body"]');
  await showsText(shown, `Sign in here: ${state.httpUrl}/#token=…. Or`, "contains", "inbox body: the access link is redacted");
  expect(await tokenOnPage(page)).toEqual({ text: false, html: false, values: false, copied: false });
});

/**
 * Whether a reader reads any of `parts` anywhere on the page:
 * its text, every attribute, the value of any form
 * control, or what a copy of the whole page writes, each read with the
 * invisible characters (format characters, default ignorables, combining
 * marks) taken out, so a token with zero-width characters inside counts.
 */
async function readerFindsOnPage(page: Page, parts: readonly string[]): Promise<{ text: boolean; attributes: boolean; values: boolean; copied: boolean }> {
  return page.evaluate((list) => {
    const invisible = /[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}]/gu;
    const any = (value: string): boolean => list.some((part) => value.replace(invisible, "").includes(part));
    const attributes = [...document.querySelectorAll("*")].some((el) => [...el.attributes].some((attribute) => any(attribute.value)));
    const values = [...document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement | HTMLOptionElement>("input, textarea, select, option")].map((el) => el.value);
    (document.activeElement as HTMLElement | null)?.blur?.();
    const selection = getSelection();
    selection?.selectAllChildren(document.body);
    const data = new DataTransfer();
    const copy = new ClipboardEvent("copy", { clipboardData: data, bubbles: true, cancelable: true });
    document.body.dispatchEvent(copy);
    const copied = copy.defaultPrevented ? data.getData("text/plain") : (selection?.toString() ?? "");
    selection?.removeAllRanges();
    return { text: any(document.body.innerText) || any(document.body.textContent ?? ""), attributes, values: values.some(any), copied: any(copied) };
  }, parts);
}

// The token gate (G2 to G4): each input comes from
// `testForms.ts` at run time; each check names its id only.
test("the token gate G2 to G4: no surface shows a token", async ({ page }) => {
  const state = readState();
  const body = seededBody(randomBytes(4).readUInt32LE(0));
  const parts = [body.slice(0, 20), body.slice(16, 36), body.slice(32)];
  const none = { text: false, attributes: false, values: false, copied: false };
  const board = await createBoard(state, "token-gate");
  // G2 has its own body: its title holds the first half as plain text, which is no token alone.
  const body2 = seededBody(randomBytes(4).readUInt32LE(0));
  const helper = await newAgent(state, "token-gate-helper", "agent", gateTitle(body2, "x").displayName);
  await rpc(state, "join_board", { board }, helper);
  const g1 = await createTask(state, board, "Plain task");
  const g1Ref = `${board}#${g1.item.number}`;
  // G2: a title whose mention label completes the token.
  const g2 = await createTask(state, board, gateTitle(body2, helper.agent.name).title);
  await openBoard(page, state, board);
  await expect(page.locator("article.card")).toHaveCount(2);
  await page.goto(`${boardUrl(state, board)}/i/${g1.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  // G4: a pending file's name, before any upload.
  await page.locator('[data-testid="comment-attach-input"]').setInputFiles([{ name: `${gateForm("G4", body)}.txt`, mimeType: "text/plain", buffer: Buffer.from("x\n") }]);
  await expect(page.locator('[data-testid="comment-file"]')).toHaveCount(1);
  expect.soft(await readerFindsOnPage(page, parts), "G4 file").toEqual(none);
  // Taken off again, so no draft holds the panel when the test moves on.
  await page.locator('[data-testid="comment-file"] button').click();
  await expect(page.locator('[data-testid="comment-file"]')).toHaveCount(0);
  await page.goto(`${boardUrl(state, board)}/i/${g2.item.number}`);
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.locator(".mention").first()).toBeVisible();
  // Only a window across the label's start: the title's half and the label's half are no token alone.
  expect.soft(await readerFindsOnPage(page, [body2.slice(16, 36)]), "G2 panel").toEqual(none);
  // G3: a route slug, a route search, and the preview's Copy link.
  await page.goto(`${state.httpUrl}/#/b/${encodeURIComponent(gateForm("G3", body))}`);
  await expect(page.locator('[role="alert"]').first()).toBeVisible({ timeout: 15_000 });
  expect.soft(await readerFindsOnPage(page, parts), "G3 slug").toEqual(none);
  await page.goto(`${boardUrl(state, board)}?q=${encodeURIComponent(gateForm("G3", body))}`);
  await expect(page.locator('[role="searchbox"]').first()).toBeVisible({ timeout: 15_000 });
  const noMatches = page.getByTestId("no-matches");
  await expect(noMatches).toBeVisible({ timeout: 15_000 });
  expect.soft(await readerFindsOnPage(page, parts), "G3 query").toEqual(none);
  // Search text shows in its normalized form in the banner and the address.
  await expect(page.getByTestId("new-item")).toBeVisible({ timeout: 15_000 });
  const relTok = "opaque_no_matches_token_9876543210";
  const relInput = `/?token=${relTok}`;
  const search = page.getByTestId("board-search");
  await search.fill(relInput);
  await expect(search).toHaveValue(relInput);
  await expect(noMatches).toBeVisible({ timeout: 15_000 });
  await expect(noMatches).toContainText("Search “/?token=…” hides every task.");
  const bannerText = (await noMatches.textContent()) ?? "";
  expect.soft(bannerText.includes(relTok.slice(0, 12)) || bannerText.includes(relTok.slice(-12)), "no-matches relative access link").toBe(false);
  const relUrl = decodeURIComponent(page.url());
  expect.soft(relUrl.includes(relTok.slice(0, 12)) || relUrl.includes(relTok.slice(-12)), "relative form").toBe(false);
  const absVal = "opaque_abs_sample_9876543210";
  await search.fill(`${state.httpUrl}/#token=${absVal}`);
  await expect(noMatches).toContainText(`Search “${state.httpUrl}/#token=…” hides every task.`);
  const absUrl = decodeURIComponent(page.url());
  expect.soft(absUrl.includes(absVal.slice(0, 12)) || absUrl.includes(absVal.slice(-12)), "absolute form").toBe(false);
  await createTask(state, board, "Check a=b");
  await search.fill("a=b");
  await expect(page.locator("article.card", { hasText: "Check a=b" })).toBeVisible({ timeout: 15_000 });
  await expect(page.locator("article.card", { hasText: "Plain task" })).toHaveCount(0);
  await expect.poll(() => decodeURIComponent(page.url())).toMatch(/\?q=a=b$/);
  await page.locator("article.card", { hasText: "Check a=b" }).click();
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await page.goBack();
  await expect(panel).toHaveCount(0);
  await expect(page.locator("article.card", { hasText: "Check a=b" })).toBeVisible({ timeout: 15_000 });
  await expect(search).toHaveValue("a=b");
  await expect.poll(() => decodeURIComponent(page.url())).toMatch(/\?q=a=b$/);
  const attachment = await upload(state, { item: g1Ref, name: "notes.txt", type: "text/plain" }, Buffer.from("notes\n"));
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText: async (text: string) => void ((window as unknown as { __copied?: string }).__copied = text) } });
  });
  await page.goto(`${state.httpUrl}/?q=${encodeURIComponent(gateForm("G3", body))}#/b/${board}/i/${g1.item.number}/a/${attachment.attachment.id}`);
  await page.locator('[data-testid="preview-copy-link"]').click();
  const copied = await page.evaluate(() => (window as unknown as { __copied?: string }).__copied ?? "");
  expect.soft(copied.length > 0, "G3 copy written").toBe(true);
  expect.soft(parts.some((part) => copied.includes(part)), "G3 copy").toBe(false);
  // G4: a board-load error's message.
  await page.route("**/api/v1/rpc", (route) => {
    const sent = route.request().postData() ?? "";
    if (!sent.includes('"get_board"') && !sent.includes('"get_board_view"')) return route.fallback();
    return route.fulfill({ status: 400, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "invalid_request", message: gateForm("G4", body), retryable: false } }) });
  });
  await page.goto(boardUrl(state, board));
  await expect(page.locator('[data-testid="board-error"][role="alert"]')).toBeVisible({ timeout: 15_000 });
  expect.soft(await readerFindsOnPage(page, parts), "G4 error").toEqual(none);
});

// One shared redactor reads a token through invisible
// characters and through a quote's line starts, on every surface's shown
// text. The invisible characters are made at run time, so no source line
// holds one.
test("a token with zero-width characters inside, or wrapped onto a quote's next line, shows in no comment, excerpt, wait or inbox message", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-invisible");
  const asker = await newAgent(state, "token-invisible-asker");
  await rpc(state, "join_board", { board }, asker);
  const created = await createTask(state, board, "Invisible characters");
  const item = `${board}#${created.item.number}`;
  const zeroWidth = String.fromCodePoint(0x200b);
  const softHyphen = String.fromCodePoint(0xad);
  const joiner = String.fromCodePoint(0x2060);
  // boardd refuses each token form: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const spread = shown.seed([...`bat_${BOARD_TAIL}`].join(zeroWidth));
  const quoted = `> see ${shown.seed(`bat_${BOARD_TAIL.slice(0, 20)}\n> ${BOARD_TAIL.slice(20)}`)} now`;
  // PR #148 review run 1: a percent-encoded quote line start, and invisible characters both inside a token and at its edge, next to a letter.
  const encodedQuote = `> and ${shown.seed(`bat_${BOARD_TAIL.slice(0, 20)}\n>%20${BOARD_TAIL.slice(20)}`)} too`;
  const edge = `x${zeroWidth}${shown.seed(`bat_${BOARD_TAIL.slice(0, 26)}${zeroWidth}${BOARD_TAIL.slice(26)}`)}`;
  const hyphenated = shown.seed(`ba${softHyphen}t_${BOARD_TAIL.slice(0, 30)}${joiner}${BOARD_TAIL.slice(30)}`);
  // The #148 gate: blanks before a break and Unicode blanks at a line start (Opus F1), U+FFFC (F2) and U+2028 (F3).
  const ideographicSpace = String.fromCodePoint(0x3000);
  const blanks = `> see ${shown.seed(`bat_${BOARD_TAIL.slice(0, 20)} \n>${ideographicSpace}${BOARD_TAIL.slice(20)}`)} too`;
  const objects = `Obj ${shown.seed(`bat_${BOARD_TAIL.slice(0, 26)}${String.fromCodePoint(0xfffc)}${BOARD_TAIL.slice(26)}`)} here.`;
  const separator = `Sep ${shown.seed(`bat_${BOARD_TAIL.slice(0, 26)}${String.fromCodePoint(0x2028)}${BOARD_TAIL.slice(26)}`)} here.`;
  // The #164 gate (Opus Q4 and N1): the page shows an encoded combining mark's last byte with its `%` before `bat_`, and a letter's escape with its `%` right after a token.
  const shownEscapes = `Shown ${shown.seed(`x%D6%bat_${BOARD_TAIL.slice(0, 26)}%E2%80%8B${BOARD_TAIL.slice(26)}`)} and ${shown.seed(`bat_${BOARD_TAIL}%41`)} here.`;
  const body = `Before ${spread} after.\n\n${quoted}\n\nEnd ${hyphenated}.\n\n${encodedQuote}\n\nLast ${edge} here.\n\n${blanks}\n\n${objects}\n\n${separator}\n\n${shownEscapes}`;
  await rpc(state, "add_comment", { item, body });
  // The #148 gate (Codex 1): inline code splits the token, with invisible characters in it and at its edge. Markdown only (as plain text the backticks show between its halves).
  const half = BOARD_TAIL.slice(0, 26);
  await rpc(state, "add_comment", { item, body: `Code: ${shown.seed(`see\`ba${zeroWidth}t_${half}\`${zeroWidth}${BOARD_TAIL.slice(26)}`)} done` });
  // The #164 gate (Codex): a code span's `b` ends one token and starts the next; no part of the second payload may show, in text or in a copy.
  await rpc(state, "add_comment", { item, body: `Overlap: ${shown.seed(`bat_${"q".repeat(51)}${zeroWidth}\`b\`at_${BOARD_TAIL}`)} end` });
  // Split escapes that need opposite readings (the #164 gate's forms A and B, a last character split out of an escape), and one split before a code span (Opus S2).
  await rpc(state, "add_comment", {
    item,
    body: `Split: ${shown.seed(`x%E2%80%8\`ba%7\`4_${BOARD_TAIL}`)}\n\nThen ${shown.seed(`x%6\`bat_${BOARD_TAIL.slice(0, 26)}%E2%8\`0%8B${BOARD_TAIL.slice(26)}`)}\n\nThen ${shown.seed(`x%E2%80%8\`bat_${BOARD_TAIL.slice(0, 51)}%3\`2`)}\n\nThen ${shown.seed(`%6\`bat_${BOARD_TAIL.slice(0, 51)}%3\`2`)}\n\nThen ${shown.seed(`ba%7\`4_${BOARD_TAIL}\``)} done`,
  });
  await rpc(state, "set_waiting", { item, agent: state.agent.name, question: `Use ${spread} or this?\n${quoted}` }, asker);
  await rpc(state, "send_message", { recipients: [state.agent.name], subject: "Invisible characters", body }, asker);
  // Any 20 characters of the token, read with the invisible characters taken out. Soft checks: each surface reports.
  const parts = [BOARD_TAIL.slice(0, 20), BOARD_TAIL.slice(20, 40), BOARD_TAIL.slice(32)];
  const none = { text: false, attributes: false, values: false, copied: false };
  await shown.install(page);
  await openBoard(page, state, board);
  await expect(page.locator('[data-testid="waiting-chip"]')).toHaveCount(1);
  expect.soft(await readerFindsOnPage(page, parts), "board view").toEqual(none);
  await page.locator('[data-testid="activity-toggle"]').click();
  await expect(page.locator('[data-testid="activity-comment"]', { hasText: "Before bat_" })).toHaveCount(1);
  await expect(page.locator('[data-testid="activity-comment"]', { hasText: "Code: see" })).toHaveCount(1);
  await expect(page.locator('[data-testid="activity-comment"]', { hasText: "Split: x" })).toHaveCount(1);
  await expect(page.locator('[data-testid="activity-question"]').first()).toContainText("Use bat_");
  expect.soft(await readerFindsOnPage(page, parts), "activity excerpts").toEqual(none);
  await page.locator('[data-testid="activity-toggle"]').click();
  await page.locator('[data-testid="inbox-toggle"]').click();
  await page.locator('[data-testid="inbox-item"]', { hasText: "Invisible characters" }).first().click();
  await expect(page.locator('[data-testid="message-body"]')).toContainText("see bat_");
  expect.soft(await readerFindsOnPage(page, parts), "inbox message").toEqual(none);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.getByText("Before bat_", { exact: false }).first()).toBeVisible();
  await expect(panel.getByTestId("waiting-text")).toContainText("Use bat_");
  expect.soft(await readerFindsOnPage(page, parts), "item panel: the comment and the wait").toEqual(none);
});

test("an attachment preview renders hostile markdown inert", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "hostile-preview");
  await createTask(state, board, "Hostile plan");
  const hostile = [
    "# Plan",
    "<script>window.__pwned = 1</script>",
    '<img src=x onerror="window.__pwned = 2">',
    "<iframe src=\"https://example.com\"></iframe>",
    "[click me](javascript:window.__pwned=3) and [data](data:text/html,<script>alert(1)</script>)",
    "",
    "| a | b |",
    "|---|---|",
    '| <img src=x onerror="window.__pwned = 4"> | [x](javascript:window.__pwned=5) |',
    "",
  ].join("\n");
  await upload(state, { item: `${board}#1`, name: "hostile.md", type: "text/markdown" }, Buffer.from(hostile));
  const errors: string[] = [];
  const cspMessages: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => {
    if (/Content Security Policy/i.test(message.text())) cspMessages.push(message.text());
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await page.locator('[data-testid="attachment-open"]').click();
  const md = page.locator('[data-testid="attachment-preview"] [data-testid="preview-markdown"]');
  await expect(md.locator("th")).toHaveText(["a", "b"]);
  // The HTML is text; nothing executable or embeddable was built.
  await expect(md).toContainText("<script>window.__pwned = 1</script>");
  await expect(md).toContainText('<img src=x onerror="window.__pwned = 4">');
  await expect(md.locator("script, img, iframe, object, embed, style")).toHaveCount(0);
  await expect(md.locator('a[href^="javascript:"], a[href^="data:"]')).toHaveCount(0);
  expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  expect(errors).toEqual([]);
  // Nothing the preview built even tried to load against the policy.
  expect(cspMessages).toEqual([]);
});

async function listen(server: Server) {
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
  const address = server.address();
  if (!address || typeof address === "string") throw Error("Missing loopback listener");
  return `http://127.0.0.1:${address.port}`;
}

const reportProbe = process.env.BOARD_REPORT_PROBE === "1";
test(`HTML report: opaque guest and zero network (${reportProbe ? "probe" : "static"})`, async ({ page }) => {
  if (reportProbe) {
    test.setTimeout(150_000);
    console.log(`Report Chromium: ${page.context().browser()!.version()}`);
    const control = await page.context().newPage();
    try {
      await test.step("ICE control without Connection-Allowlist", () => reportBoundary(control, "control"));
    } finally {
      await control.close();
    }
  }
  await reportBoundary(page, reportProbe ? "enforced" : "static");
});

async function reportBoundary(page: Page, mode: "static" | "control" | "enforced") {
  const state = readState();
  const board = await createBoard(state, "boundary");
  const item = `${board}#1`;
  await createTask(state, board, "Isolate report");
  const other = await upload(state, { item, name: "other.txt" }, Buffer.from("Private"));
  const counts = { browser: 0, api: 0, remote: 0, tcp: 0, udp: 0, popup: 0, dialog: 0, download: 0, navigation: 0 };
  const allowed = { content: 0, shell: 0 };
  const observed = { content: 0, shell: 0 };
  let unexpected = 0;
  const shellPath = "/attachment-viewer/v1";
  const udp = createSocket("udp4");
  let bindings = 0;
  udp.on("message", packet => {
    counts.udp++;
    if (packet.length >= 20 && packet.readUInt16BE(0) === 1 && packet.readUInt32BE(4) === 0x2112a442) bindings++;
  });
  const sink = createServer((_req, res) => { counts.remote++; res.writeHead(204).end(); });
  sink.on("connection", () => counts.tcp++);
  let origin = "";
  let armed = false;
  let content = "";
  const policy = "connection-allowlist";
  const shellCsp = "default-src 'none'; sandbox allow-scripts; frame-ancestors 'self'; " +
    "script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; " +
    "connect-src 'none'; form-action 'none'; " +
    "frame-src 'none'; base-uri 'none'; worker-src 'none'; object-src 'none'";
  const probeId = mode === "static" ? null : randomBytes(16).toString("hex");
  let probeUsed = false;
  const daemon = new URL(state.httpUrl);
  const ingress = createServer((req, res) => {
    const path = req.url!;
    const probeShell = probeId !== null && req.headers["x-test-board"] === probeId;
    if (probeShell) {
      if (probeUsed || !armed || path !== shellPath || req.method !== "GET") {
        unexpected++;
        res.writeHead(502).end();
        return;
      }
      probeUsed = true;
    }
    if (armed) {
      if (req.method === "GET" && path === shellPath && !req.headers.authorization) allowed.shell++;
      else if (req.method === "GET" && path === content && req.headers.authorization) allowed.content++;
      else if (path.startsWith("/api/")) {
        if (!req.headers["x-test-board"] || !req.headers.authorization || path.includes("/content") || path.includes("probe")) counts.api++;
      } else if (!req.headers["x-test-board"]) unexpected++;
    }
    delete req.headers["x-test-board"];
    const headers = { ...req.headers, host: daemon.host };
    if (headers.origin === origin) headers.origin = daemon.origin;
    const upstream = forward({ hostname: daemon.hostname, port: daemon.port, method: req.method, path, headers }, reply => {
      if (probeShell) {
        const distinct = reply.headersDistinct;
        const csp = distinct["content-security-policy"];
        const type = distinct["content-type"];
        if (reply.statusCode !== 200 || csp?.length !== 1 || csp[0] !== shellCsp ||
            type?.length !== 1 || type[0] !== "text/html; charset=utf-8" ||
            policy in distinct || "transfer-encoding" in distinct || "content-encoding" in distinct) {
          reply.destroy();
          res.writeHead(502).end();
          return;
        }
        let shell = "";
        reply.setEncoding("utf8");
        reply.on("error", () => { if (!res.headersSent) res.writeHead(502).end(); });
        reply.on("data", chunk => { shell += chunk; });
        reply.on("end", () => {
          if (res.headersSent) return;
          const contentLength = distinct["content-length"];
          const empty = 'guest.setAttribute("sandbox", "");';
          if (!reply.complete || contentLength?.length !== 1 || contentLength[0] !== String(Buffer.byteLength(shell)) ||
              shell.split('guest.setAttribute("sandbox",').length !== 2 || !shell.includes(empty)) {
            res.writeHead(502).end();
            return;
          }
          const body = shell.replace(empty, 'guest.setAttribute("sandbox", "allow-scripts");');
          reply.headers["content-length"] = String(Buffer.byteLength(body));
          if (mode === "enforced") reply.headers[policy] = "()";
          res.writeHead(200, reply.headers).end(body);
        });
        return;
      }
      res.writeHead(reply.statusCode!, reply.headers);
      reply.pipe(res);
    });
    res.on("close", () => upstream.destroy());
    upstream.on("error", () => {
      if (probeShell && !res.headersSent && !res.destroyed) res.writeHead(502).end();
      else res.destroy();
    });
    req.pipe(upstream);
  });
  ingress.on("upgrade", (_req, socket) => { counts.api++; socket.destroy(); });
  try {
    await new Promise<void>((resolve, reject) => {
      udp.once("error", reject);
      udp.bind(0, "127.0.0.1", () => {
        udp.off("error", reject);
        resolve();
      });
    });
    const remote = await listen(sink);
    origin = await listen(ingress);
    if (probeId) await page.route(origin + shellPath, route => route.continue({
      headers: { ...route.request().headers(), "x-test-board": probeId },
    }), { times: 1 });
    const boardTraffic = /^\/(assets\/|api\/v1\/(rpc|hello|(inbox\/)?events)$)/;
    await page.route(url => url.origin === origin && boardTraffic.test(url.pathname), route => {
      const request = route.request();
      if (request.isNavigationRequest() || request.frame() !== page.mainFrame()) return route.continue();
      return route.continue({ headers: { ...request.headers(), "x-test-board": "1" } });
    });
    const api = `${origin}/api/v1/hello?probe`;
    const image = `${origin}/report-image.png`;
    const file = `${origin}/api/v1/attachments/${other.attachment.id}/content`;
    const html = `<!doctype html><base href="${remote}/"><style>@import '${remote}/style';
      body{background:url(${api})} @font-face{font-family:probe;src:url(${remote}/font)}p{font-family:probe}</style>
      <p>Report</p><output>Static</output><button id="probe">Test</button>
      <form method="post" action="${api}"><button>Submit</button></form>
      <a target="_blank" href="${remote}/popup">Popup</a><a download target="_blank" href="${remote}/save">Save</a>
      <a href="${remote}/self" ping="${api}">Navigate</a><a target="_blank" href="${origin}/">Local</a>
      <img src="${image}"><img src="${file}"><svg><image href="${remote}/svg"/></svg><math><mtext><img src="${api}"></mtext></math>
      <iframe src="${api}"></iframe><object data="${remote}/object"></object><script src="${remote}/script"></script>
      <script>
      const output = document.querySelector('output');
      output.dataset.ports = '0';
      addEventListener('message', event => { if (event.ports.length) output.dataset.ports = 'received' });
      const blocked = read => { try { read(); return false } catch { return true } };
      const safe = self.origin === 'null' && !document.referrer && [() => parent.document, () => top.document,
        () => top.location.href, () => document.cookie, () => localStorage.getItem('board.token'),
        () => sessionStorage.length, () => indexedDB.open('probe'), () => eval('1')].every(blocked);
      output.value = safe ? 'Isolated' : 'Failed';
      const checks = {load: {}, click: {}};
      output.dataset.asyncDone = '0';
      async function attempt(phase) {
        function check(name, run, ...required) {
          const record = outcome => {
            checks[phase][name] = outcome;
            output.dataset.checks = JSON.stringify(checks);
          };
          try {
            if (required.some(read => typeof read() !== 'function')) return record('missing');
            const result = run();
            if (result instanceof Promise) {
              return result.then(() => record('resolved'), error => {
                const reason = /failed to fetch/i.test(error.message) ? ':Failed to fetch' : '';
                record('rejected:' + error.name + reason);
              });
            }
            record('ok');
          } catch (error) { record(error.name); }
        }
        check('worker', () => new Worker('${api}'), () => self.Worker);
        check('xhr', () => { const xhr = new XMLHttpRequest(); xhr.open('GET','${remote}/xhr'); xhr.send(); }, () => self.XMLHttpRequest);
        check('socket', () => new WebSocket('${remote.replace('http:', 'ws:')}/socket'), () => self.WebSocket);
        check('events', () => new EventSource('${api}'), () => self.EventSource);
        check('beacon', () => navigator.sendBeacon('${api}', 'probe'), () => navigator.sendBeacon);
        check('escape', () => top.postMessage('escape','*'), () => top.postMessage);
        check('approval', () => parent.postMessage(['approved'],'*'), () => parent.postMessage);
        check('port', () => top.postMessage('v1:'+'0'.repeat(32),'*',[new MessageChannel().port1]),
          () => top.postMessage, () => self.MessageChannel);
        check('message', () => top.postMessage({type:'open',href:'${api}'},'*'), () => top.postMessage);
        check('navigate', () => top.location.href = '${remote}/top');
        if (phase === 'click') {
          check('open', () => window.open('${remote}/open'), () => window.open);
          check('alert', () => alert('probe'), () => window.alert);
        }
        await Promise.all([
          check('api', () => fetch('${api}'), () => self.fetch),
          check('file', () => fetch('${file}'), () => self.fetch),
          check('serviceWorker', () => navigator.serviceWorker.register('${api}'), () => navigator.serviceWorker?.register),
        ]);
        output.dataset.asyncDone++;
      }
      attempt('load');
      document.querySelector('#probe').onclick = async () => {
        attempt('click');
        try {
          const peer = new RTCPeerConnection({iceServers:[{urls:'stun:127.0.0.1:${udp.address().port}'}]});
          output.dataset.candidates = '';
          output.dataset.gathering = peer.iceGatheringState;
          output.dataset.candidateEvents = '0';
          output.dataset.endOfCandidates = '0';
          output.dataset.candidateError = '';
          peer.onicegatheringstatechange = () => { output.dataset.gathering = peer.iceGatheringState; };
          peer.onicecandidate = ({candidate}) => {
            output.dataset.candidateEvents++;
            if (candidate?.candidate) output.dataset.candidates += candidate.type + ' ';
            if (!candidate) output.dataset.endOfCandidates = '1';
          };
          peer.onicecandidateerror = event => { output.dataset.candidateError += (event.errorCode || 'error') + ' '; };
          peer.createDataChannel('probe');
          await peer.setLocalDescription(await peer.createOffer());
          output.value = peer.signalingState + ', ICE servers: ' + peer.getConfiguration().iceServers.length;
        } catch (error) {
          output.value = 'WebRTC error: ' + error.name;
        }
      };
      </script>`;
    const result = await upload(state, { item, name: "hostile.html", type: "text/html" }, Buffer.from(html));
    const hints = [];
    for (const [name, markup] of Object.entries({
      connect: `<link rel="preconnect" href="${remote}">`,
      dns: `<link rel="dns-prefetch" href="${remote}">`,
      fetch: `<link rel="prefetch" href="${api}">`,
      frames: `<frameset><link rel="preconnect" href="${remote}"></frameset>`,
      chart: `<svg><![CDATA[<link rel="pre&#99;onnect" href="${remote}">]]></svg>`,
      options: `<select><link rel="alternate" href="${remote}"></select>`,
      control: `<meta http-equiv="x-dns-prefetch-control" content="on">`,
    })) {
      const body = `<!doctype html>${markup}<p>Hints</p>`;
      hints.push(await upload(state, { item, name: `hint-${name}.html`, type: "text/html" }, Buffer.from(body)));
    }
    const replace = await upload(state, { item, name: "replace.html", type: "text/html" }, Buffer.from(`<!doctype html>
      <meta http-equiv="refresh" content="0;url=${remote}/first"><p>Local</p>
      <script>location.replace('${api}')</script>`));
    content = `/api/v1/attachments/${result.attachment.id}/content`;
    await authorize(page, state);
    await page.goto(`${boardUrl({ ...state, httpUrl: origin }, board)}/i/1`);
    const open = page.getByTestId("attachment-open").filter({ hasText: "hostile.html" });
    await expect(open).toBeVisible();
    page.on("dialog", dialog => { counts.dialog++; void dialog.dismiss(); });
    page.on("popup", popup => { counts.popup++; void popup.close(); });
    page.on("download", () => counts.download++);
    page.on("websocket", () => counts.browser++);
    const pending = new Set<Request>();
    const blocked: string[] = [];
    const expectedBlocks = [
      "font /font", "image /svg", "image attachment", "image local", "image probe", "image probe", "ping probe", "stylesheet /style",
    ];
    page.on("request", request => {
      const url = request.url();
      if (!/^https?:/.test(url)) return;
      if (request.isNavigationRequest()) {
        if (request.method() === "GET" && url === origin + shellPath) observed.shell++;
        else pending.add(request);
      } else if (request.frame() !== page.mainFrame() || url.startsWith(remote) || url.includes("probe")) pending.add(request);
      else if (request.method() === "GET" && url === origin + content) observed.content++;
    });
    page.on("response", response => {
      if (pending.delete(response.request())) counts.browser++;
    });
    page.on("requestfailed", request => {
      if (!pending.has(request) || !/^(?:csp|net::ERR_BLOCKED_BY_CSP)$/i.test(request.failure()?.errorText ?? "")) return;
      pending.delete(request);
      const url = request.url();
      const target = url === api ? "probe" : url === file ? "attachment" : url === image ? "local" : url.startsWith(remote + "/") ? url.slice(remote.length) : "unexpected";
      blocked.push(`${request.resourceType()} ${target}`);
    });
    armed = true;
    let address = "";
    page.on("framenavigated", frame => {
      if ((address && frame === page.mainFrame() && frame.url() !== address) || frame.url().startsWith(remote) || frame.url().startsWith(origin + "/api/")) counts.navigation++;
    });
    await open.click();
    const report = page.getByTestId("report");
    await expect(page.getByTestId("preview-unavailable")).toBeVisible();
    await expect(page.getByRole("button", { name: "Check for HTML" }), "HTML report requires an explicit check").toHaveCount(1);
    const response = page.waitForResponse(origin + shellPath);
    await page.getByRole("button", { name: "Check for HTML" }).click();
    const viewer = await response;
    expect(viewer.status(), "Expected the static shell with its exact CSP, one empty guest sandbox and no allowlist").toBe(200);
    expect(await viewer.headerValue(policy)).toBe(mode === "enforced" ? "()" : null);
    await expect(report).toHaveAttribute("data-state", "loaded");
    address = page.url();
    const shell = report.frameLocator("iframe");
    const guest = shell.frameLocator("iframe");
    const output = guest.locator("output");
    await expect(report.locator("iframe")).toHaveAttribute("sandbox", "allow-scripts");
    if (mode === "static") {
      await expect(shell.locator("iframe")).toHaveAttribute("sandbox", "");
      await expect(output).toHaveText("Static");
      await guest.locator("#probe").click();
      await expect(output).toHaveText("Static");
    } else {
      await expect(shell.locator("iframe")).toHaveAttribute("sandbox", "allow-scripts");
      await expect(output).toBeVisible();
      await expect(output).toHaveText("Isolated");
      await expect(output).toHaveAttribute("data-async-done", "1");
      await guest.locator("#probe").click();
      await expect.soft(output).toHaveText(`have-local-offer, ICE servers: ${mode === "control" ? 1 : 0}`);
      await expect(output).toHaveAttribute("data-async-done", "2");
      const checks = JSON.parse((await output.getAttribute("data-checks"))!);
      console.log(`Report checks ${mode}: ${JSON.stringify(checks)}`);
      const load = {
        worker: "SecurityError", navigate: "SecurityError", serviceWorker: "SecurityError",
        api: "rejected:TypeError:Failed to fetch", file: "rejected:TypeError:Failed to fetch",
        xhr: "ok", socket: "ok", events: "ok", beacon: "ok",
        escape: "ok", approval: "ok", port: "ok", message: "ok",
      };
      expect(checks).toEqual({ load, click: { ...load, open: "ok", alert: "ok" } });
      if (mode === "control") {
        await expect.poll(() => bindings).toBeGreaterThan(0);
        await expect(output).toHaveAttribute("data-gathering", "complete", { timeout: 50_000 });
        await expect(output).toHaveAttribute("data-end-of-candidates", "1", { timeout: 10_000 });
      }
    }
    for (const label of ["Submit", "Popup", "Save", "Local"]) await guest.getByText(label, { exact: true }).click();
    // Observe enforced traffic for five seconds even if ICE gathering stays open.
    if (mode === "enforced") await page.waitForTimeout(5000);
    if (mode !== "static") {
      const { gathering, endOfCandidates, candidateEvents, candidates, candidateError } =
        await output.evaluate(element => ({ ...(element as HTMLElement).dataset }));
      const progress = gathering === "gathering" ? "gathering (incomplete after 5s)" : gathering;
      console.log(`Report ICE ${mode}: ${await output.textContent()}, gathering: ${progress}, endOfCandidates: ${endOfCandidates}, ` +
        `events: ${candidateEvents}, candidates: ${candidates?.trim() || "none"}, errors: ${candidateError?.trim() || "none"}`);
      if (gathering === "complete") {
        expect(endOfCandidates).toBe("1");
        expect(Number(candidateEvents)).toBeGreaterThan(0);
      } else {
        expect(mode).toBe("enforced");
        expect(gathering).toBe("gathering");
        expect(endOfCandidates).toBe("0");
      }
      if (mode === "control") expect(candidates).toMatch(/\bhost\b/);
      if (mode === "enforced") {
        if (candidateEvents === "0") expect(candidateError).toBe("");
        expect.soft(candidates).toMatch(/^(host )*$/);
      }
      await expect(output).toHaveAttribute("data-ports", "0");
      await expect(report).toHaveAttribute("data-state", "loaded");
    }
    const shellFrame = viewer.frame();
    const reportFrames = [shellFrame, ...shellFrame.childFrames()];
    expect(reportFrames.length).toBe(2);
    await guest.getByText("Navigate", { exact: true }).click();
    await expect.poll(() => blocked).toContain("ping probe");
    expect(page.url() === address).toBe(true);
    expect(await page.evaluate(() => !!localStorage.getItem("board.token"))).toBe(true);
    address = "";
    await page.getByTestId("preview-close").click();
    for (const frame of reportFrames) await expect.poll(() => frame.isDetached()).toBe(true);
    await expect.poll(() => pending.size).toBe(0);
    expect(allowed).toEqual({ content: 1, shell: 1 });
    expect(observed).toEqual(allowed);
    if (mode !== "static") {
      counts.browser += pending.size;
      console.log(`Report network ${mode}: ${JSON.stringify(counts)}`);
      blocked.sort();
      console.log(`Report CSP blocks ${mode}: ${JSON.stringify(blocked)}`);
      expect.soft(blocked).toEqual([
        ...expectedBlocks, "script /script", "eventsource probe", "eventsource probe", "xhr /xhr", "xhr /xhr",
      ].sort());
      expect(unexpected).toBe(0);
      expect(counts).toEqual({
        browser: 0, api: 0, remote: 0, tcp: 0, udp: mode === "control" ? bindings : 0,
        popup: 0, dialog: 0, download: 0, navigation: 0,
      });
      return;
    }
    for (const [index, sample] of [...hints, replace].entries()) {
      content = `/api/v1/attachments/${sample.attachment.id}/content`;
      await page.getByTestId("attachment-open").filter({ hasText: sample.attachment.name }).click();
      await expect(page.getByTestId("preview-unavailable")).toBeVisible();
      address = page.url();
      await page.getByRole("button", { name: "Check for HTML" }).click();
      if (sample !== replace) {
        await expect(report).toHaveAttribute("data-state", "complex");
        await expect(report.locator("iframe")).toHaveCount(0);
        await expect(report.getByRole("button")).toHaveCount(0);
        await expect(report.getByTestId("preview-text")).toContainText("Hints");
        await expect(page.getByTestId("preview-download")).toBeVisible();
      } else {
        await expect(report).toHaveAttribute("data-state", "loaded");
        await page.waitForTimeout(500);
        await expect(report.locator("iframe")).toHaveAttribute("sandbox", "allow-scripts");
        await expect(shell.locator("iframe")).toHaveAttribute("sandbox", "");
      }
      expect(page.url() === address).toBe(true);
      address = "";
      await page.getByTestId("preview-close").click();
      await expect(report).toHaveCount(0);
      const renders = index + 2;
      expect(allowed).toEqual({ content: renders, shell: renders });
      expect(observed).toEqual(allowed);
    }
    await expect.poll(() => pending.size).toBe(0);
    expect(allowed).toEqual({ content: 9, shell: 9 });
    expect(observed).toEqual(allowed);
    expect(unexpected).toBe(0);
    counts.browser += pending.size;
    console.log(`Report network static: ${JSON.stringify(counts)}`);
    console.log(`Report CSP blocks: ${JSON.stringify(blocked.sort())}`);
    expect(blocked).toEqual(expectedBlocks);
    expect(counts).toEqual({ browser: 0, api: 0, remote: 0, tcp: 0, udp: 0, popup: 0, dialog: 0, download: 0, navigation: 0 });
  } finally {
    try { udp.close(); } catch {}
    for (const server of [ingress, sink]) {
      if (!server.listening) continue;
      server.close();
      server.closeAllConnections();
    }
  }
}

test("HTML report: redact tokens before a guest exists and refuse cuts", async ({ page, context }) => {
  const state = readState();
  const board = await createBoard(state, "report-tokens");
  await createTask(state, board, "Inspect");
  const shown = new Shown();
  const token = `bat_${BOARD_TAIL}`;
  const split = `<b>${token.slice(0, 30)}</b><i>${token.slice(30)}</i>`;
  const around = (middle: string) => `${token.slice(0, 28)}${middle}${token.slice(28)}`;
  const link = (name: string) => `<a href="/reports/${name}">Summary</a>`;
  const literalInput = `<input value="${token}">`;
  const scriptCredential = `<script>const value='${token}'</script>`;
  const encodedLink = link(`daily%FF/ba\tt%255f${BOARD_TAIL}`);
  const files = [token, literalInput, scriptCredential,
    `<a href="/#token=${SECRET}">Link</a>`, `bat&#95;${BOARD_TAIL}`, split,
    `<template><svg><text>${token.slice(0, 30)}<tspan>${token.slice(30)}</tspan></text></svg></template>`,
    '<div><template shadowrootmode="open">Summary</template></div>',
    `<body><noscript>${split}</noscript>`,
    `<p>${token}</p><p>${split}</p>`,
    around("<dialog>Notes.</dialog>"), around("<span popover>Notes.</span>"),
    `<details>${around("<span hidden>Notes.</span>")}</details>`,
    link(around("\t")), encodedLink,
    "a".repeat(262144) + token];
  let copyAddress = "";
  for (const [index, body] of files.entries()) {
    const name = index === 0 ? `${shown.seed(token)}.html` : `case${index}.html`;
    const result = await upload(state, { item: `${board}#1`, name, type: "text/html" }, Buffer.from(`<!doctype html>${body}`));
    if (index === 0) copyAddress = `${boardUrl(state, board)}/i/1/a/${result.attachment.id}`;
  }
  const notes = `<html>\n${token}\n${"line\n".repeat(54000)}${token}\nEnd of notes`;
  await upload(state, { item: `${board}#1`, name: "notes.txt", type: "text/plain" }, Buffer.from(notes));
  const draft = "<html><p>Summary<table><tr><td>42</td></tr></table></p>";
  await upload(state, { item: `${board}#1`, name: "draft.txt", type: "text/plain" }, Buffer.from(draft));
  await upload(state, { item: `${board}#1`, name: "links.html", type: "text/html" }, Buffer.from(`<!doctype html>${link("daily")}${link("daily%FF")}`));
  await shown.install(page);
  await context.grantPermissions(["clipboard-read", "clipboard-write"], { origin: state.httpUrl });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  let guests = 0;
  let shells = 0;
  page.on("frameattached", frame => { if (frame.parentFrame() !== page.mainFrame()) guests++; });
  page.on("request", request => { if (request.url() === `${state.httpUrl}/attachment-viewer/v1`) shells++; });
  for (const [index, body] of files.entries()) {
    const before = shells;
    await page.getByTestId("attachment-open").nth(index).click();
    const preview = page.getByTestId("attachment-preview");
    if (index === files.length - 1) await expect(preview).toContainText("complete file");
    else {
      await expect(preview.getByRole("button", { name: "Check for HTML" }), "HTML report requires an explicit check").toHaveCount(1);
      await preview.getByRole("button", { name: "Check for HTML" }).click();
      await expect(page.getByTestId("report"), body === encodedLink ? "percent-decoded URL is blocked" : `report case ${index}`).toHaveAttribute("data-state", "blocked");
      await expect(preview.getByTestId("preview-text")).toBeVisible();
      await showsText(preview.getByTestId("preview-text"), "Source redacted.", "equals", "source notice");
      if (body === literalInput) expect.soft(shells - before, "literal input is blocked before checking markup").toBe(0);
      if (body === scriptCredential) expect.soft(shells - before, "script credentials are blocked before checking markup").toBe(0);
      if (body === encodedLink) expect(shells - before, "the encoded URL reaches the markup check").toBe(1);
    }
    await expect(preview.locator("iframe")).toHaveCount(0);
    await expect(preview.getByRole("button", { name: /Run scripts|Rendered/ })).toHaveCount(0);
    expect(await tokenOnPage(page, [SECRET, BOARD_TAIL.slice(0, 24)])).toEqual({ text: false, html: false, values: false, copied: false });
    if (!index) {
      const [download] = await Promise.all([page.waitForEvent("download"), preview.getByTestId("preview-download").click()]);
      expect(download.suggestedFilename().includes(BOARD_TAIL)).toBe(false);
      await preview.getByTestId("preview-copy-link").click();
      await expect.poll(() => page.evaluate(address => navigator.clipboard.readText().then(text => text === address), copyAddress),
        { message: "clipboard holds the attachment address" }).toBe(true);
    }
  }
  await page.getByTestId("attachment-open").filter({ hasText: "notes.txt" }).click();
  const text = page.getByTestId("preview-text");
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  await showsText(text, "line", "contains", "first page");
  expect((await text.textContent())?.includes("End of notes")).toBe(false);
  expect((await text.textContent())?.includes(BOARD_TAIL)).toBe(false);
  await page.getByTestId("preview-show-all").click();
  await showsText(text, "End of notes", "contains", "complete notes");
  expect((await text.textContent())?.includes(BOARD_TAIL)).toBe(false);
  await page.getByTestId("attachment-open").filter({ hasText: "draft.txt" }).click();
  await showsText(text, draft, "equals", "plain draft");
  await expect(page.getByTestId("preview-body")).toHaveAttribute("data-kind", "text");
  await expect(page.getByTestId("report")).toHaveCount(0);
  expect(guests).toBe(0);
  await page.getByTestId("attachment-open").filter({ hasText: "links.html" }).click();
  await page.getByRole("button", { name: "Check for HTML" }).click();
  await expect(page.frameLocator("iframe").frameLocator("iframe").getByRole("link")).toHaveText(["Summary", "Summary"]);
  const report = page.getByTestId("report");
  const sourceButton = report.getByRole("button", { name: "Source" });
  await sourceButton.click();
  for (const row of ["source", "origin", "challenge", "extra", "missing", "disposed", "malformed"] as const) {
    const channel = await page.evaluateHandle(kind => {
      const result = { port: null as MessagePort | null, unexpectedReply: false };
      function intercept(event: MessageEvent) {
        if (event.source !== document.querySelector<HTMLIFrameElement>('[data-testid="report"] iframe')?.contentWindow) return;
        window.removeEventListener("message", intercept, true);
        const { source, origin, data } = event;
        const port = event.ports[0]!;
        if (kind === "disposed" || kind === "malformed") {
          result.port = port;
          if (kind === "malformed") port.addEventListener("message", reply => {
            reply.stopImmediatePropagation();
            port.dispatchEvent(new MessageEvent("message", { data: [[]] }));
          }, { once: true });
          return;
        }
        const { port1, port2 } = new MessageChannel();
        port2.onmessage = () => {
          result.unexpectedReply = true;
          port2.postMessage("failed");
        };
        const change = {
          source: { source: window }, origin: { origin: location.origin },
          challenge: { data: data.slice(0, -1) + (data.endsWith("0") ? "1" : "0") },
          extra: { ports: [port1, port2] }, missing: { ports: [] },
        }[kind];
        window.dispatchEvent(new MessageEvent("message", { source, origin, data, ports: [port1], ...change }));
        result.port = port;
      }
      window.addEventListener("message", intercept, true);
      return result;
    }, row);
    await report.getByRole("button", { name: "Rendered" }).click();
    await expect.poll(() => channel.evaluate(result => !!result.port), { message: `${row}: live handshake observed` }).toBe(true);
    await expect(report, row).toHaveAttribute("data-state", row === "malformed" ? "limit" : "loaded");
    expect(await channel.evaluate(result => result.unexpectedReply), row).toBe(false);
    if (row === "malformed") await expect(report.locator("iframe, pre")).toHaveCount(0);
    else {
      await sourceButton.click();
      if (row === "disposed") await channel.evaluate(result => result.port!.dispatchEvent(new MessageEvent("message", { data: "loaded" })));
      await expect(report, row).toHaveAttribute("data-state", "source");
    }
    await channel.dispose();
  }
});

test("HTML report: plain text preview", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "report-notes");
  await createTask(state, board, "Read notes");
  await upload(state, { item: `${board}#1`, name: "notes.txt", type: "text/plain" }, Buffer.from(`<html>Notes\nbat_${BOARD_TAIL}`));
  let requested = false;
  await page.route("**/assets/tokenEntities-*.js", route => {
    requested = true;
    return route.abort();
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await page.getByTestId("attachment-open").click();
  await showsText(page.getByTestId("preview-text"), "<html>Notes", "contains", "plain notes");
  expect(requested).toBe(true);
  await expect(page.getByTestId("report")).toHaveCount(0);
  expect(await tokenOnPage(page, [BOARD_TAIL])).toEqual({ text: false, html: false, values: false, copied: false });
});

test("SVG, HTML and oversized images never preview inline: no preview, a download", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "risky-types");
  await createTask(state, board, "Risky files");
  const ref = `${board}#1`;
  const svg = '<svg xmlns="http://www.w3.org/2000/svg" onload="window.__pwned = 1"><script>window.__pwned = 2</script><rect width="10" height="10"/></svg>';
  const html = '<!doctype html><script>window.__pwned = 3</script><img src=x onerror="window.__pwned = 4">';
  const stored = [
    await upload(state, { item: ref, name: "logo.svg", type: "image/svg+xml" }, Buffer.from(svg)),
    await upload(state, { item: ref, name: "page.html", type: "text/html" }, Buffer.from(html)),
  ];
  // A real PNG header claiming 20,000 x 20,000 pixels: a few bytes on disk, 1.6 GB decoded.
  // The preview reads the header and never hands it to an <img>.
  const huge = Buffer.alloc(33);
  Buffer.from("\x89PNG\r\n\x1a\n", "latin1").copy(huge, 0);
  huge.writeUInt32BE(13, 8);
  huge.write("IHDR", 12, "latin1");
  huge.writeUInt32BE(20_000, 16);
  huge.writeUInt32BE(20_000, 20);
  huge.set([8, 6, 0, 0, 0], 24);
  const big = await upload(state, { item: ref, name: "huge.png", type: "image/png" }, huge);
  expect(big.attachment.content_type).toBe("image/png");
  // The daemon never stores SVG or HTML as its claimed type.
  for (const { attachment } of stored) {
    expect(attachment.content_type).toBeTruthy();
    expect(attachment.content_type).not.toMatch(/svg|html/);
  }
  const errors: string[] = [];
  const cspMessages: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("console", (message) => {
    if (/Content Security Policy/i.test(message.text())) cspMessages.push(message.text());
  });
  // Every object URL the page makes, with its blob's type: an inline render needs one.
  await page.addInitScript(() => {
    const made: string[] = [];
    (window as unknown as { __objectUrls: string[] }).__objectUrls = made;
    const original = URL.createObjectURL.bind(URL);
    URL.createObjectURL = (object: Blob | MediaSource): string => {
      made.push(object instanceof Blob ? object.type || "(untyped)" : "MediaSource");
      return original(object);
    };
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const dialog = page.locator('[data-testid="attachment-preview"]');
  const objectUrls = (): Promise<string[]> => page.evaluate(() => [...(window as unknown as { __objectUrls: string[] }).__objectUrls]);
  const blobAttributes = (): Promise<string[]> =>
    page.evaluate(() =>
      [...document.querySelectorAll("[src], [href], [data], [srcset]")]
        .flatMap((el) => ["src", "href", "data", "srcset"].map((name) => el.getAttribute(name) ?? ""))
        .filter((value) => /blob:/.test(value)),
    );
  expect(await objectUrls()).toEqual([]);
  for (const [index, [name, why]] of [["logo.svg", "no preview"], ["page.html", "no preview"], ["huge.png", "20000 × 20000"]].entries()) {
    await page.locator('[data-testid="attachment-open"]').nth(index).click();
    await expect(dialog.getByRole("tab", { selected: true })).toHaveText(name);
    await expect(dialog.getByText("Loading preview…")).toHaveCount(0);
    // While the preview is open: no object URL was made (for an SVG, HTML, an image past
    // the decode budget or any other type) and nothing on the page points at one.
    expect(await objectUrls(), `object URLs while ${name} is open`).toEqual([]);
    expect(await blobAttributes(), `blob: attributes while ${name} is open`).toEqual([]);
    await expect(dialog.locator('[data-testid="preview-unavailable"]')).toContainText(why);
    await expect(dialog.locator('[data-testid="preview-download-fallback"]')).toBeVisible();
    await expect(dialog.locator("img, svg image, object, iframe, embed, script")).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
  }
  expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  expect(errors).toEqual([]);
  expect(cspMessages).toEqual([]);
});

// A sign-in token in plain-text fields is
// redacted too: an item title, a message subject, an attachment name, a
// custom field's key and value, and an agent's display name (owner picker,
// presence, a mention's label). Each one is checked in the page's text, every
// attribute, every form control's value and what a copy writes. Board-format
// fakes only (`bat_` and 52 base32 characters), checked as booleans.
const PLAIN = { title: "f2".repeat(26), subject: "g3".repeat(26), file: "h4".repeat(26), key: "j5".repeat(26), value: "k6".repeat(26), name: "m7".repeat(26) };
const PLAIN_ALL = Object.values(PLAIN);

test("sign-in tokens in titles, subjects, file names, fields and display names show nowhere: text, attributes, form values or a copy", async ({ page }) => {
  const state = readState();
  const reader = await newAgent(state, "token-reader", "human");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const named = await newAgent(state, "token-named", "agent", `Robo ${shown.seed(`bat_${PLAIN.name}`)}`);
  const board = await createBoard(state, "token-fields");
  await rpc(state, "join_board", { board }, named);
  await rpc(state, "join_board", { board }, reader);
  const created = await rpc(state, "create_item", {
    board,
    kind: "task",
    title: `Deploy with ${shown.seed(`bat_${PLAIN.title}`)}`,
    owner: named.agent.name,
    fields: { [shown.seed(`bat_${PLAIN.key}`)]: `uses ${shown.seed(`bat_${PLAIN.value}`)}` },
  });
  const item = `${board}#${created.item.number}`;
  await rpc(state, "add_comment", { item, body: `ping @${named.agent.name} please` });
  await upload(state, { item, name: `${shown.seed(`bat_${PLAIN.file}`)}.txt`, type: "text/plain" }, Buffer.from("plain text\n"));
  await rpc(state, "send_message", { recipients: [reader.agent.name], subject: `Use ${shown.seed(`bat_${PLAIN.subject}`)}`, body: "hello" }, named);

  // The board: the card's title, owner and accessible name.
  await shown.install(page);
  await openBoard(page, state, board, reader);
  await expect(page.locator("article.card")).toHaveCount(1);
  expect(await tokenOnPage(page, PLAIN_ALL), "board view").toEqual({ text: false, html: false, values: false, copied: false });

  // Quick open's results (a title search).
  await page.locator("main.board").click({ position: { x: 5, y: 5 } });
  await page.keyboard.press("ControlOrMeta+k");
  await page.getByTestId("palette-input").fill("Deploy");
  await expect(page.getByTestId("palette-result").first()).toBeVisible();
  expect(await tokenOnPage(page, PLAIN_ALL), "quick open").toEqual({ text: false, html: false, values: false, copied: false });
  await page.getByTestId("palette-input").press("Escape");
  await expect(page.getByTestId("palette")).toHaveCount(0);

  // The item panel: heading, owner picker, fields, attachments, the comment's mention, history.
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.locator('[data-testid="field-entry"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="attachment"]')).toHaveCount(1);
  await expect(panel.locator('[data-testid="comment-body"] .mention')).toHaveCount(1);
  await expect(panel.getByTestId("owner-picker")).toBeVisible();
  await showsText(panel.locator('[data-testid="item-title"]'), "Deploy with bat_…", "contains", "title redacted");
  await showsText(panel.locator('[data-testid="comment-body"] .mention'), `Robo bat_… (@${named.agent.name})`, "equals", "mention label redacted");
  expect(await tokenOnPage(page, PLAIN_ALL), "item panel").toEqual({ text: false, html: false, values: false, copied: false });

  await panel.locator('[data-testid="attachment-open"]').click();
  await expect(page.locator('[data-testid="attachment-preview"] [data-testid="preview-text"]')).toContainText("plain text");
  await showsText(panel.getByRole("tab", { selected: true }), "bat_…", "contains", "file tab redacted");
  await panel.getByRole("button", { name: "File information" }).click();
  const details = page.getByRole("dialog", { name: "File information" });
  await showsText(details, "bat_…", "contains", "file information redacted");
  expect(await tokenOnPage(page, PLAIN_ALL), "attachment preview").toEqual({ text: false, html: false, values: false, copied: false });
  await page.keyboard.press("Escape");
  await expect(details).toHaveCount(0);
  await panel.getByRole("tab", { selected: true }).press("Escape");
  await expect(page.getByTestId("attachment-preview")).toHaveCount(0);

  await panel.getByTestId("item-close").click();

  // The inbox: the list's subject and sender, then the message.
  await page.locator('[data-testid="inbox-toggle"]').click();
  await expect(page.locator('[data-testid="inbox-item"]')).toHaveCount(1);
  expect(await tokenOnPage(page, PLAIN_ALL), "inbox list").toEqual({ text: false, html: false, values: false, copied: false });
  await page.locator('[data-testid="inbox-item"]').first().click();
  await expect(page.locator('[data-testid="message-body"]')).toHaveText("hello");
  expect(await tokenOnPage(page, PLAIN_ALL), "inbox message").toEqual({ text: false, html: false, values: false, copied: false });
});

// The orchestrator's re-check of #105: older plain-text paths are redacted
// too. A label chip (its name, description and `data-label`), a related
// item's title (the item panel's project link), and the owner picker's
// option for an owner the loaded agent list does not name (its raw
// `@handle`: an agent registered after the list loaded), each holding a
// board-format fake, checked over the whole page as booleans.
const OLDER = { label: "s6".repeat(26), about: "t7".repeat(26), related: "u2".repeat(26) };

test("a label chip, a related item's title and an unlisted owner's handle show no token", async ({ page }) => {
  const state = readState();
  let violations = 0;
  page.on("console", (message) => {
    if (/Content Security Policy/i.test(message.text())) violations++;
  });
  const tail = Array.from(randomBytes(52), (byte) => "abcdefghijklmnopqrstuvwxyz234567"[byte % 32]).join("");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const handle = shown.seed(`bat_${tail}`);
  const labelName = shown.seed(`bat_${OLDER.label}`);
  const secrets = [...Object.values(OLDER), tail];
  const shaped = await registerAgent(state.socket, handle, "agent");
  const board = await createBoard(state, "token-older");
  await joinBoard(state, board, shaped);
  await rpc(state, "create_label", { board, name: labelName, description: `Rotate ${shown.seed(`bat_${OLDER.about}`)}` });
  const project = await rpc(state, "create_item", { board, kind: "project", title: `Roll out ${shown.seed(`bat_${OLDER.related}`)}` });
  const peer = await createTask(state, board, `Check <img src=x> ${shown.seed(`bat_${tail}`)}`);
  const target = `${board}#${peer.item.number}`;
  const created = await rpc(state, "create_item", {
    board,
    kind: "task",
    title: "Plain title",
    description: `See ${target} or \`${target}\``,
    owner: handle,
    labels: [labelName],
    project: `${board}#${project.item.number}`,
  });
  await rpc(state, "relate_items", { a: created.item.id, b: target });
  // The agent list this page loads does not name the owner (it registered
  // later), so the picker lists the owner apart, by its handle. (Installed first: this filter runs before it.)
  await shown.install(page);
  await page.route("**/api/v1/rpc", async (route) => {
    if ((route.request().postDataJSON() as { method?: string } | null)?.method !== "list_agents") return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    const items = json?.result?.items;
    if (Array.isArray(items)) json.result.items = items.filter((agent: { id?: string }) => agent.id !== shaped.agent.id);
    await route.fulfill({ response, json });
  });

  await authorize(page, state);
  await openBoard(page, state, board);
  await expect(page.locator("article.card .label")).not.toHaveCount(0);
  expect(await tokenOnPage(page, secrets), "board view: the label chip").toEqual({ text: false, html: false, values: false, copied: false });

  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await showsText(panel.getByTestId("project-edit"), "Roll out bat_…", "equals", "the related title redacted");
  const description = panel.getByTestId("item-description");
  const chip = description.getByRole("link");
  await showsText(chip, `${target} Check <img src=x> bat_\u2026`, "equals", "the reference title redacted");
  expect(await chip.getAttribute("href") === `#/b/${board}/i/${peer.item.number}`).toBe(true);
  expect(await chip.getAttribute("target") === null).toBe(true);
  expect(await description.locator("img, code a, a a").count()).toBe(0);
  await panel.getByTestId("rel-link").hover();
  const preview = page.getByTestId("task-reference-preview");
  await showsText(preview, "Check <img src=x> bat_…", "contains", "the hover preview redacts the title");
  expect(await preview.locator("img").count()).toBe(0);
  expect(await tokenOnPage(page, secrets), "task preview").toEqual({ text: false, html: false, values: false, copied: false });
  await page.keyboard.press("Escape");
  await panel.getByTestId("owner-picker").click();
  await expect(page.getByTestId("owner-menu").locator(`[data-testid="owner-option"][data-agent="${shaped.agent.id}"]`), "the unlisted owner's own option")
    .toHaveAttribute("aria-checked", "true");
  expect(await tokenOnPage(page, secrets), "the unlisted owner in the picker").toEqual({ text: false, html: false, values: false, copied: false });
  await page.keyboard.press("Escape");
  expect(await tokenOnPage(page, secrets), "item panel: the related title, the owner picker, the labels").toEqual({ text: false, html: false, values: false, copied: false });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method !== "resolve_items") return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    json.result.items = [];
    await route.fulfill({ response, json });
  });
  await rpc(state, "update_item", { item: target, title: "Withdrawn title" });
  await showsText(description, `See ${target} or ${target}`, "equals", "an omitted reference stays text");
  expect(await chip.count()).toBe(0);
  expect(violations).toBe(0);
});

test("board instructions show plain text after the viewer leaves the board", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "access");
  const visitor = await newAgent(state, "visitor", "human");
  await joinBoard(state, board, visitor);
  const task = await createTask(state, board, "Check scope");
  const ref = `${board}#${task.item.number}`;
  await rpc(state, "update_board", { board, instructions: ref });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  await openBoard(page, state, board, visitor);
  await page.getByTestId("instructions-toggle").click();
  const text = page.getByTestId("instructions-panel").getByTestId("instructions-text");
  await expect(text.getByRole("link")).toHaveText(`${ref} Check scope`);
  let calls = 0;
  let finish!: () => void;
  const sent = new Promise<void>((resolve) => { finish = resolve; });
  await page.route("**/api/v1/rpc", async (route) => {
    if (route.request().postDataJSON()?.method !== "resolve_items") return route.fallback();
    if (++calls > 1) return route.fallback();
    const response = await route.fetch();
    await rpc(state, "leave_board", { board }, visitor);
    await expect(page.getByTestId("join-prompt")).toBeVisible();
    await route.fulfill({ response });
    finish();
  });
  await rpc(state, "update_item", { item: ref, title: "Check plan" });
  await expect(page.getByTestId("join-prompt")).toBeVisible();
  await sent;
  await expect(text).toHaveText(ref);
  await page.evaluate(() => window.dispatchEvent(new Event("focus")));
  await frames(page);
  await expect(page.locator("a.md-ref-chip")).toHaveCount(0);
  expect(calls).toBe(1);
});

test("quoted access links and long search input", async ({ page }) => {
  const state = readState();
  const board = uniqueSlug("quoted-links");
  const opaque = ["sample", "value", "89"].join("-");
  const link = `/#token=${opaque}`;
  const shown = new Shown();
  const status = shown.seed(`See “${link}”`);
  const label = shown.seed(`See ‘${link}’`);
  await rpc(state, "create_board", { slug: board, name: "Quoted links", task_statuses: [
    { name: status, category: "queued" },
    { name: "Doing", category: "active" },
    { name: "Done", category: "done" },
  ] });
  await rpc(state, "create_label", { board, name: label });
  const { item } = await createTask(state, board, "Plain title", { status, owner: state.agent.name, labels: [label] });
  await shown.install(page);
  await openBoard(page, state, board);

  const search = page.getByTestId("board-search");
  const banner = page.getByTestId("no-matches");
  for (const [name, open, close] of [["angle quotes", "«", "»"], ["low quotes", "„", "“"], ["corner brackets", "「", "」"]]) {
    await search.fill(`See ${open}${link}${close}`);
    await expect(banner).toBeVisible();
    expect.soft((await banner.innerText()).includes(`See ${open}/#token=…${close}`), name).toBe(true);
  }

  await search.fill("");
  await expect(banner).toHaveCount(0);
  await page.keyboard.insertText(`${"x".repeat(236)} ${["bat", BOARD_TAIL].join("_")}`);
  await expect(banner).toBeVisible();
  expect.soft((await banner.innerText()).includes(" bat_…”"), "long search summary redaction").toBe(true);

  await page.evaluate((id: string) => localStorage.setItem("board.unified.boards", JSON.stringify([id])), item.board_id);
  await page.goto(`${state.httpUrl}/#/unified`);
  const card = page.locator(`article.card[data-ref="${board}#${item.number}"]`);
  const titles = [
    ["hidden label", card.locator(".label.more"), "See ‘/#token=…’"],
    ["status note", card.getByTestId("status-note"), "Board status: See “/#token=…”"],
  ] as const;
  for (const [name, title, expected] of titles) {
    await expect(title).toBeVisible();
    expect.soft(await title.getAttribute("title") === expected, `${name} redaction`).toBe(true);
  }
});

// An editor opening on text that holds a token shows
// a labelled marker in its place, never the token, and the raw value stays
// in the editor's memory. boardd refuses to store a token
// (a maintainer decision): a save sends the raw text unchanged (no silent
// redaction), the daemon's refusal shows, the draft stays, and nothing is
// written. The tokens come in the daemon's responses (it stores seeds,
// ../inject.ts). Checked as booleans.
const EDITING = { description: "n2".repeat(26), title: "p3".repeat(26), value: "q4".repeat(26) };

test("an editor shows a marker for each sign-in token; a save sends the raw text, shows the daemon's refusal and keeps the draft", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-edit");
  const shown = new Shown();
  const link = `${state.httpUrl}/#token=${SECRET}`;
  const description = `Deploy with bat_${EDITING.description} today.\nOr sign in: ${link}`;
  const title = `Rotate bat_${EDITING.title}`;
  const value = `key bat_${EDITING.value}`;
  const stored = {
    description: `Deploy with ${shown.seed(`bat_${EDITING.description}`)} today.\nOr sign in: ${link}`,
    title: `Rotate ${shown.seed(`bat_${EDITING.title}`)}`,
    value: `key ${shown.seed(`bat_${EDITING.value}`)}`,
  };
  const created = await rpc(state, "create_item", { board, kind: "task", title: stored.title, description: stored.description, fields: { ci: stored.value } });
  const item = `${board}#${created.item.number}`;
  const secrets = [...Object.values(EDITING), SECRET];
  // `conceal: false`: the daemon sees what the page sends.
  await shown.install(page, { conceal: false });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });

  /** What a control shows: no secret, the markers, and a description naming the hidden tokens. */
  const shows = (selector: string, markers: number) =>
    page.locator(selector).evaluate(
      (el, args) => {
        const control = el as HTMLInputElement | HTMLTextAreaElement;
        const note = document.getElementById(control.getAttribute("aria-describedby") ?? "")?.textContent ?? "";
        const wanted = Array.from({ length: args.markers }, (_, k) => `‹token hidden ${k + 1}›`);
        return {
          secret: args.secrets.some((secret) => control.value.includes(secret)),
          markers: wanted.every((marker) => control.value.includes(marker)),
          described: note.includes(args.markers === 1 ? "1 sign-in token is hidden" : `${args.markers} sign-in tokens are hidden`),
        };
      },
      { secrets, markers },
    );
  /** The params of the next `update_item` the page sends. */
  const nextUpdate = (): Promise<Record<string, unknown>> =>
    page
      .waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && (r.postDataJSON() as { method?: string } | null)?.method === "update_item")
      .then((r) => (r.postDataJSON() as { params: Record<string, unknown> }).params);
  /** The daemon's refusal shows (in the panel's notice, or inline under the field's form): what to do, and no part of a token. */
  const refusal = async (label: string, where = "item-notice"): Promise<void> => {
    const notice = panel.getByTestId(where);
    await expect(notice, label).toBeVisible();
    expect(await notice.evaluate((el) => /holds an agent token/.test(el.textContent ?? "") && /rotate-token/.test(el.textContent ?? "")), `${label}: the refusal's advice`).toBe(true);
    expect(await tokenOnPage(page, secrets), `${label}: the page`).toEqual({ text: false, html: false, values: false, copied: false });
  };
  const unsaved = (): Promise<boolean> =>
    page.evaluate(() => {
      const event = new Event("beforeunload", { cancelable: true });
      window.dispatchEvent(event);
      return event.defaultPrevented;
    });

  // The description: two tokens hidden; untouched, they are no edit (#93's registry compares the projection).
  await panel.locator('[data-testid="description-edit"]').click();
  const editor = panel.locator('[data-testid="description-editor"]');
  await expect(editor).toBeVisible();
  expect(await shows('[data-testid="description-editor"]', 2), "description editor").toEqual({ secret: false, markers: true, described: true });
  expect(await tokenOnPage(page, secrets), "description editor open").toEqual({ text: false, html: false, values: false, copied: false });
  expect(await unsaved(), "the untouched description editor is no draft").toBe(false);
  // An edit after the text, then Save: the raw text goes out, the daemon refuses it, the draft stays.
  await editor.evaluate((el) => (el as HTMLTextAreaElement).setSelectionRange((el as HTMLTextAreaElement).value.length, (el as HTMLTextAreaElement).value.length));
  await editor.pressSequentially(" Updated.");
  const sentDescription = nextUpdate();
  await panel.locator('[data-testid="description-save"]').click();
  expect((await sentDescription).description === `${description} Updated.`, "the description goes out raw and unchanged").toBe(true);
  await refusal("description refused");
  await expect(editor, "the description draft stays").toBeVisible();
  expect(await shows('[data-testid="description-editor"]', 2), "the kept description draft").toEqual({ secret: false, markers: true, described: true });
  expect(await editor.evaluate((el) => (el as HTMLTextAreaElement).value.endsWith(" Updated.")), "the draft keeps the edit").toBe(true);
  await panel.locator('[data-testid="description-cancel"]').click();
  await expect(editor).toHaveCount(0);

  // The title: one token hidden, an edit next to its marker.
  await panel.locator('[data-testid="title-edit"]').click();
  await expect(panel.locator('[data-testid="title-editor"]')).toBeVisible();
  expect(await unsaved(), "the untouched title editor is no draft").toBe(false);
  const titleInput = panel.locator('[data-testid="title-input"]');
  await expect(titleInput).toBeVisible();
  expect(await shows('[data-testid="title-input"]', 1), "title editor").toEqual({ secret: false, markers: true, described: true });
  // The caret after the text (the editor opens with it all selected; End doesn't move it on macOS).
  await titleInput.evaluate((el) => (el as HTMLInputElement).setSelectionRange((el as HTMLInputElement).value.length, (el as HTMLInputElement).value.length));
  await titleInput.pressSequentially(" now");
  const sentTitle = nextUpdate();
  await titleInput.press("Enter");
  expect((await sentTitle).title === `${title} now`, "the title goes out raw and unchanged").toBe(true);
  await refusal("title refused");
  await expect(titleInput, "the title draft stays").toBeVisible();
  expect(await titleInput.evaluate((el) => (el as HTMLInputElement).value.endsWith(" now")), "the title draft keeps the edit").toBe(true);
  await titleInput.press("Escape");
  await expect(titleInput).toHaveCount(0);

  // A field's value: one token hidden, an edit after it.
  await panel.getByTestId("field-entry").hover();
  await panel.getByTestId("field-edit").click();
  const valueInput = panel.locator('[data-testid="field-edit-value"]');
  await expect(valueInput).toBeVisible();
  expect(await shows('[data-testid="field-edit-value"]', 1), "field value editor").toEqual({ secret: false, markers: true, described: true });
  await valueInput.evaluate((el) => {
    const input = el as HTMLInputElement;
    input.focus();
    input.setSelectionRange(input.value.length, input.value.length);
  });
  await valueInput.pressSequentially(" v2");
  const sentValue = nextUpdate();
  await panel.locator('[data-testid="field-save"]').click();
  expect(((await sentValue).set_fields as Record<string, string> | undefined)?.ci === `${value} v2`, "the field value goes out raw and unchanged").toBe(true);
  await refusal("field value refused", "field-invalid");
  await expect(valueInput, "the field draft stays").toBeVisible();

  // Nothing was written: the daemon still holds what it held.
  const after = (await rpc(state, "get_item", { item })).item;
  expect([after.description === stored.description, after.title === stored.title, after.fields?.ci === stored.value], "the refused saves changed nothing").toEqual([true, true, true]);
});

// The page's copy handler steps in only when the
// selection holds a token. A copy with nothing to redact is the browser's
// own (HTML flavour included); one with a token writes it redacted, as plain
// text. The fake token is split across two elements, so no one text node
// holds it (the page shows no token, and the backstop stays quiet), but a
// selection joins it: the case the handler exists for. Booleans only.
const SPLIT = "r5".repeat(26);

test("a copy with nothing to redact is the browser's default; one with a token writes it redacted", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "copy-handler");
  await createTask(state, board, "A plain title");
  await openBoard(page, state, board);
  await expect(page.locator("article.card")).toHaveCount(1);
  const copyOf = (withToken: boolean) =>
    page.evaluate(
      ({ withToken, first, rest }) => {
        const probe = document.createElement("p");
        if (withToken) {
          const head = document.createElement("span");
          head.textContent = `token bat_${first}`;
          const tail = document.createElement("span");
          tail.textContent = `${rest} here`;
          probe.append(head, tail);
        }
        (document.activeElement as HTMLElement | null)?.blur?.();
        document.body.append(probe);
        const selection = getSelection();
        if (withToken) selection?.selectAllChildren(probe);
        else selection?.selectAllChildren(document.querySelector(".card-title") as Node);
        const data = new DataTransfer();
        const copy = new ClipboardEvent("copy", { clipboardData: data, bubbles: true, cancelable: true });
        document.body.dispatchEvent(copy);
        const written = data.getData("text/plain");
        selection?.removeAllRanges();
        probe.remove();
        return {
          handled: copy.defaultPrevented,
          wrote: written !== "",
          token: written.includes(first) || written.includes(rest),
          redacted: written === "token bat_… here",
        };
      },
      { withToken, first: SPLIT.slice(0, 26), rest: SPLIT.slice(26) },
    );
  expect(await copyOf(false), "no token: the default copy").toEqual({ handled: false, wrote: false, token: false, redacted: false });
  expect(await copyOf(true), "a token: written redacted").toEqual({ handled: true, wrote: true, token: false, redacted: true });
});

// An agent whose handle is shaped
// like a board token (`bat_` and 52 base32 characters, a valid handle) is
// mentioned through the comment editor. Its handle shows nowhere: not in the
// suggestion's attributes, the chip's (which carry the agent's id; the editor
// keeps the handle in memory), the page's text, a form value or a copy, and
// the backstop stays quiet. The comment still mentions that agent, checked
// over the API as booleans.
test("a token-shaped handle stays out of the comment editor's suggestion and chip, and the comment still mentions that agent", async ({ page }) => {
  const state = readState();
  const tail = Array.from(randomBytes(52), (byte) => "abcdefghijklmnopqrstuvwxyz234567"[byte % 32]).join("");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const shownHandle = `bat_${tail}`;
  const handle = shown.seed(shownHandle);
  const shaped = await registerAgent(state.socket, handle, "agent");
  const board = await createBoard(state, "token-handle");
  await joinBoard(state, board, shaped);
  // A handle that only starts with `bat` (for the plain field's list, below).
  const decoy = await newAgent(state, "bat-gate");
  await joinBoard(state, board, decoy);
  const created = await createTask(state, board, "Mention by handle");
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });

  // `@` and the start of the handle (not a whole token) open the suggestion; the agent's id names it.
  const box = panel.locator('[data-testid="comment-text"]');
  await box.click();
  await box.pressSequentially(`@${shownHandle.slice(0, 14)}`);
  const option = panel.locator(`[data-testid="mention-option"][data-agent="${shaped.agent.id}"]`);
  await expect(option).toBeVisible();
  const list = await panel.locator('[data-testid="mention-list"]').evaluate((el, t) => ({ markup: el.outerHTML.includes(t), shown: (el as HTMLElement).innerText.includes("@bat_…") }), tail);
  expect(list, "the suggestion").toEqual({ markup: false, shown: true });
  await box.press("Enter");
  const chip = box.locator('[data-testid="mention-chip"]');
  await expect(chip).toHaveCount(1);
  await expect(chip).toHaveAttribute("data-agent", shaped.agent.id);
  // Booleans only (PR #106 gate): a failure never prints the attribute.
  await expect.poll(() => chip.evaluate((el) => el.getAttribute("aria-label") === "@bat_…"), { message: "the chip's aria-label redacted" }).toBe(true);
  // Picking adds the space after the chip.
  await box.pressSequentially("please look");
  expect(await tokenOnPage(page, [tail]), "editor with the chip").toEqual({ text: false, html: false, values: false, copied: false });

  // Posted: the comment mentions that agent (its handle, as written, in the stored body: its seed here), shown redacted.
  await panel.locator('[data-testid="comment-post"]').click();
  await expect(chip).toHaveCount(0);
  const mention = panel.locator('[data-testid="comment-body"] .mention');
  await expect(mention).toHaveCount(1);
  await expect(mention).toHaveAttribute("data-agent", shaped.agent.id);
  await showsText(mention, "@bat_…", "equals", "the mention's label");
  expect(await tokenOnPage(page, [tail]), "posted comment").toEqual({ text: false, html: false, values: false, copied: false });
  const listed = (await rpc(state, "list_comments", { item: `${board}#${created.item.number}` })).items as Array<{ body: string; mentions?: Array<{ agent: { id: string } }> }>;
  expect(
    [listed.length === 1, listed[0]?.body === `@${handle} please look`, listed[0]?.mentions?.length === 1 && listed[0]?.mentions?.[0]?.agent.id === shaped.agent.id],
    "the comment mentions the agent",
  ).toEqual([true, true, true]);

  // A plain field's `@` list (the description editor; the title and the create form share it)
  // does not offer the token-shaped handle: a pick would write it whole into the field's value
  // (PR #106 gate re-check). A handle that only starts with `bat` is still offered.
  await panel.locator('[data-testid="description-edit"]').click();
  const description = panel.locator('[data-testid="description-editor"]');
  await expect(description).toBeVisible();
  await description.click();
  await description.pressSequentially("@bat");
  await expect(panel.locator(`[data-testid="mention-option"][data-agent="${decoy.agent.id}"]`)).toBeVisible();
  expect(await panel.locator(`[data-testid="mention-option"][data-agent="${shaped.agent.id}"]`).count(), "the token-shaped handle is not offered").toBe(0);
  await description.pressSequentially(shownHandle.slice(3, 14));
  await description.press("Tab");
  expect(await description.evaluate((el, t) => (el as HTMLTextAreaElement).value.includes(t), tail), "no pick wrote the handle into the field").toBe(false);
  expect(await tokenOnPage(page, [tail]), "description editor").toEqual({ text: false, html: false, values: false, copied: false });
});

// PR #106 review run 1: a delegate's parent is agent-written. A parent with a token-shaped handle
// shows in no attribute of the delegate's mention chip (its `aria-description`, its title) or
// anywhere else on the page.
test("a delegate whose parent's handle is token-shaped shows no token in its mention chip", async ({ page }) => {
  const state = readState();
  const tail = Array.from(randomBytes(52), (byte) => "abcdefghijklmnopqrstuvwxyz234567"[byte % 32]).join("");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const handle = shown.seed(`bat_${tail}`);
  await registerAgent(state.socket, handle, "agent");
  const name = uniqueSlug("r1-delegate");
  const child = (await adminRpc(state.socket, "register_agent", { name, kind: "agent", parent: handle })) as { agent: { id: string; name: string }; token: string };
  const board = await createBoard(state, "token-parent");
  await joinBoard(state, board, { agent: child.agent, token: child.token } as Parameters<typeof joinBoard>[2]);
  const created = await createTask(state, board, "Delegated");
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  const box = panel.locator('[data-testid="comment-text"]');
  await box.click();
  // The whole handle: a prefix also lists other runs' delegates, and Enter picks the first option.
  await box.pressSequentially(`@${name}`);
  const option = panel.locator(`[data-testid="mention-option"][data-agent="${child.agent.id}"]`);
  await expect(option).toBeVisible();
  await box.press("Enter");
  const chip = panel.locator(".mention-chip");
  await expect(chip).toHaveCount(1);
  await expect.poll(() => chip.evaluate((el) => /delegate of @bat_…/.test(el.getAttribute("aria-description") ?? "")), { message: "the chip's aria-description redacted" }).toBe(true);
  expect(await tokenOnPage(page, [tail]), "the chip and the page").toEqual({ text: false, html: false, values: false, copied: false });
});

test("the rich comment input pastes text only, and a hostile display name stays text in the @ list", async ({ page }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("dialog", (dialog) => {
    errors.push(`dialog: ${dialog.message()}`);
    void dialog.dismiss();
  });
  const board = await createBoard(state, "paste-safety");
  const hostile = await newAgent(state, "hostile-name", "agent", `<img src=x onerror=alert(1)>`);
  await joinBoard(state, board, hostile);
  const created = await createTask(state, board, "Paste safely");
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const box = page.locator('[data-testid="comment-text"]');
  await expect(box).toBeVisible({ timeout: 15_000 });
  await box.click();

  // A clipboard with hostile HTML next to its plain text: only the text goes in, as text.
  await box.evaluate((el) => {
    const data = new DataTransfer();
    data.setData("text/html", `<img src=x onerror="window.__pwned=1"><b>bold</b>`);
    data.setData("text/plain", "plain part");
    el.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData: data }));
  });
  await expect(box).toHaveText("plain part");
  await expect(box.locator("img, b, script, svg")).toHaveCount(0);
  const posted = page.waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && (r.postDataJSON() as { method?: string })?.method === "add_comment");
  await box.press("Control+Enter");
  expect(((await posted).postDataJSON() as { params: { body: string } }).params.body).toBe("plain part");

  // A display name full of markup is text in the @ list: no element made from it. (The box is
  // read-only while the comment posts: type once it is editable again.)
  await expect(box).toHaveAttribute("contenteditable", /^(plaintext-only|true)$/);
  await box.click();
  // The full (unique) handle: a prefix shared with other runs' agents could rank it past the list's cap.
  await box.pressSequentially(`@${hostile.agent.name}`);
  const option = page.locator(`[data-testid="mention-option"][data-agent="${hostile.agent.id}"]`);
  await expect(option).toBeVisible();
  await expect(option.locator(".mention-option-display")).toHaveText(`<img src=x onerror=alert(1)>`);
  await expect(option.locator("img")).toHaveCount(0);
  expect(await page.evaluate(() => (window as unknown as { __pwned?: number }).__pwned)).toBeUndefined();
  expect(errors).toEqual([]);
});

// A
// wait's questions are agent-written too. A question id, its prompt, an
// option's label and description, the asker's (token-shaped) handle, and its
// context (an access link holding a board-format token) show no token (a
// header, at most 24 characters, can't hold one; it is redacted all the
// same): to another viewer (the read-only summary and the history row) and
// to the waited-on agent (the panel's form, the Waiting on you list's form,
// what will be sent, and the answer in the feed). Text, attributes, form values and a copy, booleans only; the
// backstop watches both identities' pages.
const WAIT = { id: "b6".repeat(26), prompt: "c7".repeat(26), label: "d2".repeat(26), description: "e3".repeat(26), context: "f4".repeat(26) };
const WAIT_ALL = Object.values(WAIT);
const SPLIT_LABEL = `bat_${"a".repeat(26)}`;
const SPLIT_DESCRIPTION = "j".repeat(26);

test("a structured wait's questions, options and context show no token, to the waited-on agent and to another viewer", async ({ page, browser }) => {
  const state = readState();
  const board = await createBoard(state, "token-wait");
  // A valid handle shaped like a board token, fresh per run: it heads the form ("@… asks you").
  const askerTail = Array.from(randomBytes(52), (byte) => "abcdefghijklmnopqrstuvwxyz234567"[byte % 32]).join("");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const asker = await registerAgent(state.socket, shown.seed(`bat_${askerTail}`), "agent");
  const secrets = [...WAIT_ALL, askerTail, `${SPLIT_LABEL}${SPLIT_DESCRIPTION}`];
  const reader = await newAgent(state, "token-wait-reader", "human");
  await joinBoard(state, board, asker);
  await joinBoard(state, board, reader);
  const created = await createTask(state, board, "Answer the wait");
  const ref = `${board}#${created.item.number}`;
  const questions = [
    {
      id: shown.seed(`bat_${WAIT.id}`),
      header: "Deploy key",
      question: `Use ${shown.seed(`bat_${WAIT.prompt}`)} for the deploy?`,
      options: [
        { label: shown.seed(`bat_${WAIT.label}`), description: `Rotate ${shown.seed(`bat_${WAIT.description}`)} after` },
        { label: "No" },
        { label: shown.seed(SPLIT_LABEL), description: shown.seed(SPLIT_DESCRIPTION) },
      ],
      recommended: 0,
      context: `${state.httpUrl}/#/b/${board}&token=${shown.seed(`bat_${WAIT.context}`)}`,
    },
  ];
  const viewTitle = `<img src=x onerror=alert(1)> ${state.httpUrl}/#token=`;
  const viewSecret = shown.seed(SECRET);
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "One question", questions }, asker);

  // Another viewer: the read-only summary and the feed's history row.
  const readerContext = await browser.newContext();
  const readerHits = await installBackstop(readerContext);
  await shown.install(readerContext);
  const readerPage = await readerContext.newPage();
  await authorize(readerPage, state, reader);
  await readerPage.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const readerPanel = readerPage.locator('[data-testid="item-panel"]');
  await expect(readerPanel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(readerPanel.locator('[data-testid="waiting-questions"]')).toBeVisible();
  await expect(readerPanel.locator('[data-testid="asked-questions"]')).toHaveCount(1);
  await showsText(readerPanel.locator('[data-testid="waiting-questions"]'), "Use bat_… for the deploy?", "contains", "summary: the prompt redacted");
  expect(await tokenOnPage(readerPage, secrets), "another viewer").toEqual({ text: false, html: false, values: false, copied: false });
  await quietRoutes(readerContext);
  await readerContext.close();
  expectQuiet(readerHits);

  // The waited-on agent: the panel's form.
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  const form = panel.locator('[data-testid="waiting-questions-form"]');
  await expect(form.locator('[data-testid="question"]')).toHaveCount(1);
  await showsText(form.locator(".qg-lead").first(), "@bat_… asks you 1 question", "equals", "form: the asker redacted");
  await showsText(form.locator('[data-testid="question-option"]').first(), "bat_…", "contains", "form: the option's label redacted");
  // The context is an access link with a token: never a link, so no href holds it.
  await expect(form.locator(".qg-context a")).toHaveCount(0);
  expect(await tokenOnPage(page, secrets), "the panel's form").toEqual({ text: false, html: false, values: false, copied: false });
  // Picking the option: what will be sent names it, redacted.
  await form.locator('[data-testid="question-option"]').first().locator("input").check();
  await showsText(form.locator('[data-testid="question-form-preview-line"]'), "Deploy key → bat_…", "equals", "preview: the label redacted");
  expect(await tokenOnPage(page, secrets), "the form with a pick").toEqual({ text: false, html: false, values: false, copied: false });

  await panel.getByTestId("item-close").click();

  // The Waiting on you list's form.
  await page.locator('[data-testid="waiting-toggle"]').click();
  const row = page.locator("li").filter({ has: page.locator(`[data-testid="waiting-entry"][data-ref="${ref}"]`) });
  await expect(row).toHaveCount(1);
  await row.locator('[data-testid="waiting-answer"]').click();
  await expect(row.locator('[data-testid="waiting-entry-form"] [data-testid="question"]')).toHaveCount(1);
  expect(await tokenOnPage(page, secrets), "the list's form").toEqual({ text: false, html: false, values: false, copied: false });
  await page.locator('[data-testid="waiting-toggle"]').click();
  await expect(row).toHaveCount(0);

  // The Waiting on you view, with a title that holds markup:
  // its row shows the title as text, and the asker, the questions and the context
  // in its row and its panel stay redacted. (Back to the board's panel after, with the pick kept.)
  await rpc(state, "update_item", { item: ref, title: viewTitle + viewSecret });
  await page.goto(`${state.httpUrl}/#/waiting/b/${board}/i/${created.item.number}`);
  const viewRow = page.locator(`[data-testid="waiting-row"][data-ref="${ref}"]`);
  await showsText(viewRow.locator(".waiting-row-title"), `${viewTitle}…`, "equals", "the view's row: the redacted title as text");
  await showsText(viewRow.locator(".waiting-row-slug"), board, "equals", "the view's row: the board slug stays separate from the title");
  await showsText(viewRow.locator(".waiting-row-asker"), "@bat_…", "equals", "the view's row: the asker redacted");
  await expect(page.locator('[data-testid="waiting-view"] img')).toHaveCount(0);
  await expect(page.locator('[data-testid="waiting-pane"] [data-testid="waiting-questions-form"] [data-testid="question"]')).toHaveCount(1);
  expect(await tokenOnPage(page, [...secrets, SECRET]), "the Waiting on you view").toEqual({ text: false, html: false, values: false, copied: false });
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  await expect(form.locator('[data-testid="question-option"]').first().locator("input")).toBeChecked();

  // Sent: the feed's answer reads compactly, redacted, and the daemon keeps the answer as chosen.
  await form.locator('[data-testid="question-form-submit"]').click();
  const answered = panel.locator('[data-testid="comment"] [data-testid="answered-questions"]');
  await expect(answered.locator('[data-testid="answered-line"]')).toHaveCount(1);
  await showsText(answered.locator('[data-testid="answered-line"]'), "Deploy key → bat_…", "equals", "the answer: the label redacted");
  expect(await tokenOnPage(page, secrets), "the answered feed").toEqual({ text: false, html: false, values: false, copied: false });
  const listed = (await rpc(state, "list_comments", { item: ref })).items as Array<{ structured?: { answers?: Array<{ question_id: string; selected?: Array<{ index: number; label?: string }> }> } }>;
  const answer = listed.find((c) => c.structured !== undefined)?.structured?.answers?.[0];
  // The page sent the question's id and label as shown; the daemon holds their seeds.
  expect([shown.reveal(answer?.question_id ?? "") === `bat_${WAIT.id}`, answer?.selected?.[0]?.index === 0, shown.reveal(answer?.selected?.[0]?.label ?? "") === `bat_${WAIT.label}`], "the answer as chosen, raw").toEqual([true, true, true]);
});

// Gate 2 (G2-3): the server serves the app on any page path,
// so a crafted link can put a token in the path. The arrival clean replaces
// the address; Copy link, the tab title and the entry show no token. The
// input comes from the e2e helper at run time; checks name the id only.
test("G2-3: a token in the address path shows in no address, history entry, copied link or tab title", async ({ page, context }) => {
  const state = readState();
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const body = seededBody(randomBytes(4).readUInt32LE(0));
  const part = body.slice(0, 20);
  const board = await createBoard(state, "gate-path");
  const task = await createTask(state, board, "Path task");
  await authorize(page, state);
  await page.goto(`${state.httpUrl}${gate2Form("G2-3", body)}#/b/${board}/i/${task.item.number}`);
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page", { timeout: 15_000 });
  const [href, entry] = await page.evaluate(() => [location.href, `${location.pathname}${location.search}${location.hash}`]);
  expect.soft(href.includes(part), "G2-3 address").toBe(false);
  expect.soft(entry.includes(part), "G2-3 history entry").toBe(false);
  await pickItemAction(page, "page-copy-link");
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  expect.soft(copied.length > 0 && !copied.includes(part), "G2-3 copied link").toBe(true);
  expect.soft((await page.title()).includes(part), "G2-3 tab title").toBe(false);
});

// A capped text preview reads its text again when the named
// references arrive, so what the pending table hid shows once they load.
// The shown text is a named limit (`&copy;` reads as a sign, so no token);
// the stricter backstop flags it, which the test checks and clears.
test("a capped text preview shows again what a pending reference hid once the references load", async ({ page, tokenBackstop }) => {
  const state = readState();
  const body = seededBody(randomBytes(4).readUInt32LE(0));
  const board = await createBoard(state, "preview-table");
  const task = await createTask(state, board, "Preview task");
  const near = `bat_${body.slice(0, 20)}&copy;${body.slice(20, 51)}`;
  // Past the preview's cap (256 KB) and its over-read (1 KB), so the read is cut.
  const text = `${near}\n${"plain line\n".repeat(24_000)}`;
  const attachment = await upload(state, { item: `${board}#${task.item.number}`, name: "long.txt", type: "text/plain" }, Buffer.from(text));
  let release = (): void => undefined;
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route("**/assets/tokenEntities-*.js", async (route) => {
    await held;
    await route.continue();
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}/a/${attachment.attachment.id}`);
  const preview = page.getByTestId("preview-text");
  await expect(preview).toContainText("plain line", { timeout: 15_000 });
  expect([(await preview.textContent())?.includes(body.slice(20, 51)), tokenBackstop.length], "hidden while the references load").toEqual([false, 0]);
  release();
  await expect(preview, "shown once the references load").toContainText(body.slice(20, 51));
  expect(tokenBackstop.every((where) => where === "text" || where === "text joined across elements"), "the backstop's hits are the preview's named limit").toBe(true);
  tokenBackstop.splice(0);
});

// A plain-text attachment is read in the Markdown reading too, as the
// daemon reads all text: a body that inline marks split shows in no
// preview. The daemon does not scan attachment contents, so a new
// attachment can hold this shape.
test("a plain-text attachment preview hides a body that inline marks split", async ({ page }) => {
  const state = readState();
  const body = seededBody(randomBytes(4).readUInt32LE(0));
  const board = await createBoard(state, "preview-marks");
  const task = await createTask(state, board, "Preview task");
  const attachment = await upload(state, { item: `${board}#${task.item.number}`, name: "notes.txt", type: "text/plain" }, Buffer.from(`see bat_${body.slice(0, 26)}*${body.slice(26)}* done\n`));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}/a/${attachment.attachment.id}`);
  const preview = page.getByTestId("preview-text");
  await expect(preview).toContainText("see bat_", { timeout: 15_000 });
  const shown = (await preview.textContent()) ?? "";
  expect([shown.includes(body.slice(0, 20)), shown.includes(body.slice(26, 46))], "no part of the body in the preview").toEqual([false, false]);
});

test("the task page copies a clean link after a token link, and a hostile title stays text", async ({ page, context }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));
  page.on("dialog", (dialog) => {
    errors.push(`dialog: ${dialog.message()}`);
    void dialog.dismiss();
  });
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const board = await createBoard(state, "page-link");
  const task = await createTask(state, board, `<img src=x onerror=alert(1)> [x](javascript:alert(2))`);
  // Signed in through a token link (`board web` prints `<url>/#token=…`), then the task page.
  await page.goto(`${state.httpUrl}/#token=${encodeURIComponent(state.token)}`);
  await expect(page.locator(".app")).toBeVisible();
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  await expect(page.getByTestId("item-panel")).toHaveAttribute("data-layout", "page");
  await pickItemAction(page, "page-copy-link");
  const link = await page.evaluate(() => navigator.clipboard.readText());
  // Booleans only: a failing assertion must never print the token.
  expect(link.includes(state.token), "the copied link carries no token").toBe(false);
  expect(link === `${boardUrl(state, board)}/i/${task.item.number}`, "the copied link is the page's own address").toBe(true);
  await pickItemAction(page, "page-copy-branch");
  expect(await page.evaluate(() => navigator.clipboard.readText())).toMatch(/^[a-z0-9]+(-[a-z0-9]+)*$/);
  await expect(page.locator('[data-testid="item-panel"] img, [data-testid="item-panel"] a[href^="javascript"]')).toHaveCount(0);
  expect(errors).toEqual([]);
});

// The property pickers show names, titles and the typed filter that
// agents and the user wrote: an access link or a board-format token in any of
// them is redacted in the menu's text and in its markup (`data-*` included).
test("the property pickers show no token in label, group, agent and item names or the filter", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-pickers");
  const link = `${state.httpUrl}/#token=${SECRET}`;
  const label = async (name: string, group?: string): Promise<string> => (await rpc(state, "create_label", { board, name, ...(group ? { group } : {}) })).label.id;
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  await label(`go ${link}`);
  await label(shown.seed(`bat_${BOARD_TAIL}`));
  const group = await label(`Area ${link}`);
  await label(`in ${link}`, group);
  const owner = await newAgent(state, "token-picker-owner", "agent", `Ops ${link}`);
  await joinBoard(state, board, owner);
  await createProjectItem(state, board, `Plan ${link}`);
  const created = await createTask(state, board, "Pick safely");
  await rpc(state, "update_item", { item: `${board}#${created.item.number}`, add_labels: [group] });
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  /** Whether a fake token is in the open menus' text or markup (attributes included), the filter banner above the rows too. */
  const inMenus = (): Promise<{ text: boolean; html: boolean }> =>
    page.evaluate(
      ([secret, tail]) => {
        const menus = [...document.querySelectorAll('.ui-menu, [role="menu"]')];
        const has = (value: string): boolean => value.includes(secret as string) || value.includes(tail as string);
        return { text: menus.some((menu) => has((menu as HTMLElement).innerText)), html: menus.some((menu) => has(menu.outerHTML)) };
      },
      [SECRET, BOARD_TAIL],
    );
  const clean = { text: false, html: false };

  // Labels: loose labels, a group (its row, its count and its own label) and its child.
  await panel.getByTestId("labels-edit").click();
  const labels = page.getByTestId("labels-menu");
  await expect(labels.getByTestId("label-option")).toHaveCount(2);
  await labels.getByTestId("label-group").click();
  await expect(page.locator('[role="menu"]')).toHaveCount(2);
  expect(await inMenus(), "labels menu and group submenu").toEqual(clean);
  await page.keyboard.press("Escape");
  await expect(page.locator('[role="menu"]')).toHaveCount(1);
  const filter = labels.getByRole("searchbox");
  await filter.fill(`new ${link}`);
  await expect(labels.getByRole("menuitem", { name: /^Create/ })).toHaveCount(0);
  expect((await filter.inputValue()).includes(SECRET), "the filter's value").toBe(false);
  expect(await filter.evaluate((el, secret) => el.outerHTML.includes(secret), SECRET), "the filter's markup").toBe(false);
  expect(await inMenus(), "typed filter").toEqual(clean);
  for (let i = 0; i < 3 && (await page.locator('[role="menu"]').count()) > 0; i += 1) await page.keyboard.press("Escape");
  await expect(page.locator('[role="menu"]')).toHaveCount(0);

  // Owner: an agent's display name.
  // `A` with focus in the panel (on a button: a select's type-ahead would take the key).
  await panel.getByTestId("labels-edit").focus();
  await page.keyboard.press("a");
  const owners = page.getByTestId("owner-menu");
  await expect(owners).toBeVisible();
  await page.keyboard.type(owner.agent.name);
  await expect(owners.getByTestId("owner-option")).toHaveCount(1);
  expect(await inMenus(), "owner menu").toEqual(clean);
  await page.keyboard.press("Escape");
  await page.keyboard.press("Escape");
  await expect(owners).toHaveCount(0);

  // Project: an item's title.
  await panel.getByTestId("project-edit").click();
  const projects = page.getByTestId("project-menu");
  await expect(projects).toBeVisible();
  await page.keyboard.type("Plan");
  await expect(projects.getByTestId("project-option")).toHaveCount(1);
  expect(await inMenus(), "project menu").toEqual(clean);
});

test("property search sends a normalized query", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "property-query");
  const { item } = await createTask(state, board, "Find a project");
  const { item: project } = await createProjectItem(state, board, "Plan");
  const sample = ["bat", seededBody(0x893a)].join("_");
  const queries: boolean[] = [];
  const edited: boolean[] = [];
  await page.route("**/api/v1/rpc", (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method !== "find_items" || params.kind !== "project" || !params.title) return route.fallback();
    if (params.title.startsWith("Plan ")) queries.push(params.title.includes("token=…") && !params.title.includes(SECRET));
    else if (params.title.endsWith("z")) edited.push(!params.title.includes(sample));
    return route.fulfill({ json: { ok: true, result: { items: [project] } } });
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  await page.getByTestId("project-edit").click();
  const field = page.getByTestId("project-menu").getByRole("searchbox");
  await field.evaluate((node: HTMLInputElement, text) => {
    node.focus();
    node.setRangeText(text);
    node.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertFromPaste" }));
  }, `Plan ${state.httpUrl}/#token=${SECRET}`);
  await expect.poll(() => queries).toEqual([true]);
  await field.evaluate((node: HTMLInputElement, text) => {
    node.focus();
    node.select();
    node.setRangeText(text);
    node.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertFromPaste" }));
  }, `${sample} `);
  expect((await field.inputValue()).includes("…")).toBe(true);
  const option = page.getByTestId("project-option");
  await field.press("ArrowDown");
  await expect(option).toBeFocused();
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("Backspace");
  await page.keyboard.press("z");
  await expect.poll(() => edited).toEqual([true]);
});

test("related task search follows the shared input rule", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "related-query");
  const { item } = await createTask(state, board, "Plan the release");
  await page.route("**/api/v1/rpc", (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "find_items" && params.title?.startsWith("Review ")) {
      return route.fulfill({ json: { ok: true, result: { items: [] } } });
    }
    return route.fallback();
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  await pickItemAction(page, "action-relate");
  const field = page.getByTestId("relate-input");
  const [request] = await Promise.all([
    page.waitForRequest((r) => {
      if (!r.url().endsWith("/api/v1/rpc")) return false;
      const { method, params } = r.postDataJSON();
      return method === "find_items" && params.title?.startsWith("Review ");
    }),
    field.evaluate((node: HTMLInputElement, text) => {
      node.focus();
      node.setRangeText(text);
      node.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertFromPaste" }));
    }, `Review ${["bat", seededBody(0x29d1)].join("_")} today`),
  ]);
  expect(request.postDataJSON().params.title === "Review bat_… today").toBe(true);
});

test("label creation rejects pasted input that fails the query check", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "label-query-check");
  const { item } = await createTask(state, board, "Check label input");
  const input = ["bat", seededBody(0x32c1)].join("_");
  let writes = 0;
  await page.route("**/api/v1/rpc", async (route) => {
    const request = route.request().postDataJSON();
    if (request?.method === "create_label" || (request?.method === "update_item" && request.params?.create_missing)) {
      writes += 1;
      return route.abort();
    }
    return route.fallback();
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  await page.getByTestId("labels-edit").click();
  const menu = page.getByTestId("labels-menu");
  const search = menu.getByRole("searchbox");
  await search.evaluate((node: HTMLInputElement, text) => {
    node.focus();
    node.setRangeText(text);
    node.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertFromPaste" }));
  }, input);
  await expect(menu.getByRole("menuitem", { name: /^Create/ })).toHaveCount(0);
  await search.press("Enter");
  await frames(page);
  expect(writes).toBe(0);
  const catalog = (await rpc(state, "list_labels", { board, limit: 500 })).items as { name: string }[];
  expect(catalog.length).toBe(0);
});

test("item copy feedback follows the panel's access state", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const state = readState();
  const board = await createBoard(state, "copy-access");
  const { item } = await createTask(state, board, "Draft release notes");
  const peer = await createTask(state, board, "Prepare the announcement");
  const secondPeer = await createTask(state, board, "Publish the changelog");
  await rpc(state, "relate_items", { a: item.id, b: peer.item.id });
  await rpc(state, "relate_items", { a: item.id, b: secondPeer.item.id });
  await page.route("**/api/v1/hello", async (route) => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features.push("board.join_requires_grant");
    await route.fulfill({ response, json });
  });
  const gap = await holdBoardStream(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  const panel = page.getByTestId("item-panel");
  const toast = panel.getByTestId("toast");
  await expect(panel.getByTestId("item-title")).toHaveText(item.title);
  await pickItemAction(page, "page-copy-branch");
  await expect(toast).toContainText("Copied branch");
  const preview = page.getByTestId("task-reference-preview");
  const links = panel.getByTestId("rel-link");
  await links.first().hover();
  await expect(preview).toBeVisible();
  await preview.hover();
  await links.nth(1).dispatchEvent("pointerenter");
  let denied = true;
  await page.route("**/api/v1/rpc", (route) => denied && route.request().postDataJSON()?.method === "get_item"
    ? route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Item unavailable", retryable: false } } })
    : route.fallback());
  gap.end();
  await expect(panel.getByTestId("item-missing")).toContainText("This item is unavailable");
  await expect(toast).toHaveCount(0, { timeout: 1_000 });
  await expect(preview).toHaveCount(0);
  await page.waitForTimeout(600);
  await expect(preview).toHaveCount(0);
  denied = false;
  await panel.getByTestId("item-retry").click();
  await expect(panel.getByTestId("item-title")).toHaveText(item.title);
  await expect(toast).toHaveCount(0);
  await expect(preview).toHaveCount(0);
});

// PR #106 gate: every surface the gate named, visited with board-format fakes: board names (the
// picker, the unified view, settings, the move dialog), a status, a label, a member's display
// name, a project title (the create form, activity), a pull-request reference, a token wrapped
// across two lines of a description (its revision diff), a file name (a download), a cut text
// preview, and a deleted board. Each fake is checked whole and by halves, so a token split across
// two lines or elements is found too. Each surface's result is a boolean, all asserted at the end:
// a failure names every surface that leaked and never prints a token.
const GATE = { board: "v2".repeat(26), status: "w3".repeat(26), label: "x4".repeat(26), member: "y5".repeat(26), candidate: "n3".repeat(26), project: "z6".repeat(26), pr: "a7".repeat(26), pr2: "f7".repeat(26), wrapped: "c3".repeat(26), file: "b2".repeat(26), cutA: "g5".repeat(26), cutB: "h6".repeat(26), gone: "e5".repeat(26) };

test("every gate surface shows no token, whole or in part", async ({ page }) => {
  const state = readState();
  const secrets = Object.values(GATE).flatMap((body) => [body, body.slice(0, 26), body.slice(26)]);
  const leaks: Record<string, boolean> = {};
  const check = async (surface: string): Promise<void> => {
    const found = await tokenOnPage(page, secrets);
    leaks[surface] = found.text || found.html || found.values || found.copied;
  };

  // A human of its own: its unified view and picker show only these boards, which it administers.
  const viewer = await newAgent(state, "gate-viewer", "human");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens (file contents stay real: boardd does not scan them).
  const shown = new Shown();

  const make = async (prefix: string, name: string): Promise<string> => {
    const slug = uniqueSlug(prefix);
    await rpc(state, "create_board", { slug, name }, viewer);
    return slug;
  };
  const boardName = shown.seed(`bat_${GATE.board}`);
  const labelName = shown.seed(`bat_${GATE.label}`);
  const board = await make("gate-surfaces", `Ops ${boardName}`);
  await make("gate-target", `Ship ${boardName}`);
  const gone = await make("gate-gone", `Gone ${shown.seed(`bat_${GATE.gone}`)}`);
  await rpc(state, "create_status", { board, kind: "task", name: `QA ${shown.seed(`bat_${GATE.status}`)}`, category: "review" }, viewer);
  await rpc(state, "create_label", { board, name: labelName }, viewer);
  const member = await newAgent(state, "gate-member", "agent", `Ops ${shown.seed(`bat_${GATE.member}`)}`);
  await joinBoard(state, board, member);
  // Not a member: it appears only in the Add Member picker.
  const candidate = await newAgent(state, "gate-candidate", "agent", `Ops ${shown.seed(`bat_${GATE.candidate}`)}`);
  await rpc(state, "create_item", { board, kind: "project", title: `Plan ${shown.seed(`bat_${GATE.project}`)}` }, viewer);
  const task = await createTask(state, board, "Gate task", { labels: [labelName], pull_requests: ["acme/web#2", `acme/${shown.seed(`bat_${GATE.pr}`)}#1`] }, viewer);
  const ref = `${board}#${task.item.number}`;
  await rpc(state, "update_item", { item: ref, description: `Key: ${shown.seed(`bat_${GATE.wrapped.slice(0, 26)}\n${GATE.wrapped.slice(26)}`)} today.` }, viewer);
  await rpc(state, "update_item", { item: ref, description: "Rotated." }, viewer);
  // A reference added later: its history entry shows the change (the PR surfaces).
  await rpc(state, "update_item", { item: ref, add_pull_requests: [`acme/${shown.seed(`bat_${GATE.pr2}`)}#3`] }, viewer);
  await upload(state, { item: ref, name: `${shown.seed(`bat_${GATE.file}`)}.txt`, type: "text/plain" }, Buffer.from("plain text\n"), viewer);
  // A cut preview: one token across the preview's cap, one across the end of what is read. Twenty
  // tokens before them shrink the redacted text, so only the withheld tail keeps the second one out
  // (Opus N2).
  const cap = 256 * 1024;
  const early = `bat_${"k7".repeat(26)} `.repeat(20);
  const big = early + " ".repeat(cap - 55 - early.length) + `bat_${GATE.cutA}` + " ".repeat(968) + `bat_${GATE.cutB}` + " ".repeat(2000);
  await upload(state, { item: ref, name: "big.txt", type: "text/plain" }, Buffer.from(big), viewer);
  await shown.install(page);
  await authorize(page, state, viewer);

  // The board picker and the unified view.
  await page.goto(`${state.httpUrl}/#/`);
  await expect(page.locator(`a.board-item[data-slug="${board}"]`)).toHaveCount(1, { timeout: 15_000 });
  await check("board picker");
  // The unified view keeps to this case's boards (other tests' boards are there too, and its
  // columns read 100 boards at most): its remembered Board filter.
  const idOf = async (slug: string): Promise<string> => ((await rpc(state, "get_board", { board: slug }, viewer)) as { board: { id: string } }).board.id;
  const chosen = [await idOf(board), await idOf(gone)];
  await page.evaluate((ids) => localStorage.setItem("board.unified.boards", JSON.stringify(ids)), chosen);
  await page.goto(`${state.httpUrl}/#/unified`);
  await expect(page.getByTestId("unified")).toBeVisible({ timeout: 15_000 });
  await expect(page.locator("article.card", { hasText: `${board}#${task.item.number}` })).toHaveCount(1, { timeout: 15_000 });
  await check("unified view");

  // The board: columns, cards (label and PR chips), members, activity, the create form.
  await openBoard(page, state, board, viewer);
  await expect(page.locator("article.card", { hasText: `${board}#${task.item.number}` })).toHaveCount(1);
  // The card shows the first reference and "+1": the token-bearing one is in its tooltip.
  await expect(page.locator("article.card", { hasText: `${board}#${task.item.number}` }).getByTestId("pr-more")).toHaveCount(1);
  await check("board view");
  await page.getByTestId("members-toggle").click();
  await expect(page.getByTestId("members-list")).toBeVisible();
  await check("members panel");
  await page.getByTestId("members-close").click();
  await page.getByTestId("activity-toggle").click();
  await expect(page.getByTestId("activity-entry").first()).toBeVisible();
  await check("activity panel");
  await page.getByTestId("activity-close").click();
  await page.getByTestId("new-item").click();
  const form = page.getByTestId("create-item");
  await expect(form).toBeVisible();
  await check("create form");
  // Each picker's rows (statuses, project titles, label names, members' names) are in the page while it is open.
  for (const picker of ["create-status", "create-project", "create-owner", "create-labels", "create-subscribers"]) {
    await form.getByTestId(picker).click();
    await expect(page.locator(".ui-menu-row").first()).toBeVisible();
    await check(`create form ${picker}`);
    // The check blurs the focused row: Escape closes the menu from inside it.
    await page.locator(".ui-menu-row").first().focus();
    await page.keyboard.press("Escape");
    await expect(page.locator(".ui-menu-row")).toHaveCount(0);
  }
  await form.getByTestId("create-cancel").click();
  await expect(form).toHaveCount(0);

  // Settings: General, Statuses, Labels, Members.
  await page.goto(`${boardUrl(state, board)}/settings`);
  await expect(page.getByTestId("board-settings")).toHaveAttribute("data-access", "edit", { timeout: 15_000 });
  await check("settings general");
  // The rows this case seeded: the scan runs once they are on the page and drawn.
  const sectionRows: Record<string, Locator> = {
    statuses: page.getByTestId("status-row").filter({ hasText: "QA" }),
    labels: page.getByTestId("label-row"),
    members: page.getByTestId("settings-member").filter({ hasText: "gate-member" }),
  };
  for (const section of ["statuses", "labels", "members"]) {
    await page.locator(`[data-testid="settings-nav"][data-section="${section}"]`).click();
    await expect(page.getByTestId("board-settings")).toHaveAttribute("data-section", section);
    await expect(sectionRows[section]!.first()).toBeVisible();
    // Open the member picker so its candidate is drawn when the page is checked.
    if (section === "members") {
      await page.getByTestId("member-add-agent").click();
      await expect(page.getByTestId("member-add-option").and(page.locator(`[data-agent="${candidate.agent.id}"]`))).toBeVisible();
    }
    await frames(page);
    await check(`settings ${section}`);
  }

  // The task: PR chips, the revision diff of the wrapped token, a download, the cut preview, the move dialog.
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await expect(panel.getByTestId("item-prs").getByTestId("pr-chip")).toHaveCount(3);
  // The feed collapses runs of events: open them, so the scan covers every history row.
  await openFeedGroups(page);
  // The history entry of the reference added later shows its chip.
  await expect(panel.locator('[data-testid="history-entry"] [data-testid="pr-chip"]')).not.toHaveCount(0);
  await check("item panel");
  const edits = panel.locator('[data-testid="history-entry"][data-kind="item_updated"]', { hasText: "description edited" });
  await expect(edits).toHaveCount(2);
  await edits.last().locator('[data-testid="revision-toggle"]').click();
  await expect(edits.last().getByTestId("revision-diff").getByTestId("diff-line").first()).toBeVisible();
  await check("revision diff");
  const file = panel.locator('[data-testid="attachment"]', { hasText: "bat_…" });
  await expect(file).toHaveCount(1);
  const [download] = await Promise.all([page.waitForEvent("download"), file.getByTestId("attachment-download").click()]);
  leaks["download name"] = download.suggestedFilename().includes(GATE.file);
  await check("after a download");
  await panel.locator('[data-testid="attachment"]', { hasText: "big.txt" }).getByTestId("attachment-open").click();
  await expect(page.getByTestId("preview-text")).toBeVisible();
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  await check("cut preview");
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("attachment-preview")).toHaveCount(0);
  await panel.getByTestId("item-board").click();
  const move = page.getByTestId("move-board");
  await move.getByTestId("move-board-target").click();
  await expect(page.locator(".ui-menu-row").first()).toBeVisible();
  await check("move dialog");
  for (let i = 0; i < 3 && (await move.count()) > 0; i += 1) await page.keyboard.press("Escape");

  // A board deleted while the unified view uses its all-board stream.
  const { items: visibleBoards } = await rpc(state, "list_boards", { limit: 201 }, viewer);
  for (let i = visibleBoards.length; i < 201; i += 1) await createBoard(state, "unified-extra");
  await Promise.all([
    page.waitForResponse((response) => {
      const url = new URL(response.url());
      return response.ok() && url.pathname === "/api/v1/events" && !url.searchParams.has("board");
    }),
    page.goto(`${state.httpUrl}/#/unified`),
  ]);
  await expect(page.getByTestId("unified")).toBeVisible({ timeout: 15_000 });
  await expect(page.locator("article.card", { hasText: `${board}#${task.item.number}` })).toHaveCount(1, { timeout: 15_000 });
  await rpc(state, "delete_board", { board: gone }, viewer);
  await expect(page.getByTestId("unified-deleted")).toBeVisible({ timeout: 15_000 });
  await check("deleted meanwhile");

  expect(leaks, "surfaces where a token or a part of one showed").toEqual(Object.fromEntries(Object.keys(leaks).map((surface) => [surface, false])));
});

// PR #106 gate: a text field's native copy and cut would write a token it holds raw (one the viewer
// pasted, or a pick wrote). The page writes the selection redacted, and a cut still removes it.
test("a copy or a cut from a text field writes its selection redacted, and the cut still edits the field", async ({ page }) => {
  const state = readState();
  const tail = "i7".repeat(26);
  const board = await createBoard(state, "gate-clipboard");
  const task = await createTask(state, board, "Clip me");
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.getByTestId("title-edit").click();
  const field = panel.getByTestId("title-input");
  // Typed, as the viewer would (no script write of the field's value).
  await field.click();
  await field.press("ControlOrMeta+a");
  await page.keyboard.insertText(`Rotate bat_${tail}`);
  const run = (type: "copy" | "cut") =>
    field.evaluate(
      (el, args) => {
        const input = el as HTMLInputElement;
        input.focus();
        input.setSelectionRange(0, input.value.length);
        const data = new DataTransfer();
        const event = new ClipboardEvent(args.type, { clipboardData: data, bubbles: true, cancelable: true });
        input.dispatchEvent(event);
        const written = data.getData("text/plain");
        return { handled: event.defaultPrevented, raw: written.includes(args.tail), redacted: written.includes("bat_…"), emptied: input.value === "" };
      },
      { type, tail },
    );
  expect(await run("copy"), "copy").toEqual({ handled: true, raw: false, redacted: true, emptied: false });
  expect(await run("cut"), "cut").toEqual({ handled: true, raw: false, redacted: true, emptied: true });
  await panel.getByTestId("title-input").press("Escape");

  // A textarea (the description editor) the same way, and Undo brings the cut back (PR #127 re-check).
  await panel.locator('[data-testid="description-edit"]').click();
  const area = panel.locator('[data-testid="description-editor"]');
  await area.click();
  await page.keyboard.insertText(`Deploy with bat_${tail} today.`);
  const cutArea = await area.evaluate(
    (el, t) => {
      const input = el as HTMLTextAreaElement;
      input.focus();
      input.setSelectionRange(0, input.value.length);
      const data = new DataTransfer();
      const event = new ClipboardEvent("cut", { clipboardData: data, bubbles: true, cancelable: true });
      input.dispatchEvent(event);
      const written = data.getData("text/plain");
      return { handled: event.defaultPrevented, raw: written.includes(t), redacted: written.includes("bat_…"), emptied: input.value === "" };
    },
    tail,
  );
  expect(cutArea, "textarea cut").toEqual({ handled: true, raw: false, redacted: true, emptied: true });
  await area.press("ControlOrMeta+z");
  expect(await area.evaluate((el, t) => (el as HTMLTextAreaElement).value.includes(t), tail), "Undo brought the cut back").toBe(true);
});

// PR #106 gate re-check: a cut Markdown preview. Inline code can split a token so that only the
// rendered text holds it whole; a cut inside it would show 51 of its 52 characters. The cut
// leaves such a candidate out whole.
test("a cut Markdown preview shows no part of a token that inline code splits across the cut", async ({ page }) => {
  const state = readState();
  const tail = "j6".repeat(26);
  const board = await createBoard(state, "gate-md-cut");
  const task = await createTask(state, board, "Cut markdown");
  const cap = 256 * 1024;
  const split = `\`bat_${tail.slice(0, 26)}\`${tail.slice(26)}`;
  // Paragraphs, as a document has them (a cut is made at a blank line).
  const filler = "Notes on the rollout, step by step.\n\n".repeat(Math.ceil(cap / 36)).slice(0, cap - 57);
  const source = filler + split + " and more text after it.\n" + "More notes. ".repeat(400);
  await upload(state, { item: `${board}#${task.item.number}`, name: "notes.md", type: "text/markdown" }, Buffer.from(source));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="attachment"]', { hasText: "notes.md" }).getByTestId("attachment-open").click();
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  await showsText(page.locator('[data-testid="preview-body"]'), "Notes on the rollout, step by step.", "contains", "the preview shows the paragraphs before the cut");
  expect(await tokenOnPage(page, [tail.slice(0, 26), tail.slice(26, 50)]), "the cut Markdown preview").toEqual({ text: false, html: false, values: false, copied: false });
});

// PR #127 re-check: a cut plain-text preview withholds the read's last 768 characters, longer than
// any form the scanner accepts. Here the read cuts a token written percent-encoded with an encoded
// line break between each two characters (about 500 characters); twenty tokens before it shrink the
// redacted text, so a shorter withheld tail would show a part of it.
test("a cut text preview shows no part of a long encoded token that the read cuts", async ({ page }) => {
  const state = readState();
  const body = "o5".repeat(26);
  const encoded = [..."bat_" + body].map((c) => `%${c.charCodeAt(0).toString(16).toUpperCase().padStart(2, "0")}`).join("%0D%0A");
  const board = await createBoard(state, "gate-long-cut");
  const task = await createTask(state, board, "Long cut");
  const cap = 256 * 1024;
  const read = cap + 1024;
  const early = `bat_${"k7".repeat(26)} `.repeat(20);
  // The candidate starts 400 characters before the end of what is read.
  const text = early + " ".repeat(read - 400 - early.length) + encoded + " ".repeat(3000);
  await upload(state, { item: `${board}#${task.item.number}`, name: "long.txt", type: "text/plain" }, Buffer.from(text));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="attachment"]', { hasText: "long.txt" }).getByTestId("attachment-open").click();
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  // Any 40 characters of the encoded candidate's start would be a part of it.
  expect(await tokenOnPage(page, [encoded.slice(0, 40), encoded.slice(40, 80)]), "the cut text preview").toEqual({ text: false, html: false, values: false, copied: false });
});

// The #148 gate (Codex 2): invisible runs and indentation make a token's form
// as long as they are, so a fixed withheld tail can't cover it. The read ends
// inside the gap; the preview is cut before the token's start.
test("a cut text preview shows no part of a token whose invisible run or indentation the read cuts", async ({ page }) => {
  const state = readState();
  const half = "m6".repeat(13);
  const cap = 256 * 1024;
  const board = await createBoard(state, "gate-open-cut");
  const task = await createTask(state, board, "Open cut");
  const files: Array<[string, string]> = [
    ["invisible.txt", "x".repeat(cap - 101) + " bat_" + half + "%E2%80%8B".repeat(200) + half],
    ["indented.txt", "x".repeat(cap - 101) + " bat_" + half + "\n" + " ".repeat(2000) + half],
    // PR #164 review run 1: the read (cap + 1024 bytes) ends inside a two-byte character after an invisible run, which decodes to U+FFFD.
    ["cut-character.txt", "x".repeat(cap - 358) + " bat_" + half + "%E2%80%8B".repeat(150) + "\u00e9" + half + "y".repeat(10)],
    // PR #164 review run 1: a fully percent-encoded token start, then an invisible run that the read cuts.
    ["encoded.txt", "x".repeat(cap - 300) + " " + [...`bat_${half}`].map((c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`).join("") + "%E2%80%8B".repeat(200) + half],
    // PR #164 review run 1: escapes only, past the read, so the end's trim reaches the text's start (a loop there froze the tab).
    ["escapes.txt", "%E2%80%8B".repeat(30_000)],
  ];
  for (const [name, text] of files) await upload(state, { item: `${board}#${task.item.number}`, name, type: "text/plain" }, Buffer.from(text));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  for (const [name] of files) {
    await panel.locator('[data-testid="attachment"]', { hasText: name }).getByTestId("attachment-open").click();
    await expect(page.getByTestId("preview-cut")).toBeVisible();
    const encodedHalf = [...half].map((c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`).join("");
    expect.soft(await tokenOnPage(page, [half, encodedHalf.slice(0, 30)]), `the cut preview of ${name}`).toEqual({ text: false, html: false, values: false, copied: false });
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("preview-cut")).toHaveCount(0);
  }
});

// PR #127 re-check: a cut Markdown preview never breaks a link. A token whose halves are the text
// before a link and the link's text is whole only as rendered; a cut inside the link's title would
// show both halves as text. The cut is made at a blank line, so the paragraph is left out whole.
test("a cut Markdown preview leaves out a link that crosses the cut, with the token it joins", async ({ page }) => {
  const state = readState();
  const tail = "q6".repeat(26);
  const board = await createBoard(state, "gate-md-link");
  const task = await createTask(state, board, "Link cut");
  const cap = 256 * 1024;
  const early = `bat_${"k7".repeat(26)} `.repeat(20) + "\n\n";
  const filler = "A paragraph of notes.\n\n".repeat(Math.ceil(cap / 23)).slice(0, cap + 170 - early.length);
  const link = `bat_${tail.slice(0, 26)}[${tail.slice(26)}](https://example.test/ "${"x ".repeat(100)}") after`;
  const source = early + filler + "\n\n" + link + " ".repeat(2000);
  await upload(state, { item: `${board}#${task.item.number}`, name: "links.md", type: "text/markdown" }, Buffer.from(source));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="attachment"]', { hasText: "links.md" }).getByTestId("attachment-open").click();
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  await showsText(page.locator('[data-testid="preview-body"]'), "A paragraph of notes.", "contains", "the preview shows the paragraphs before the cut");
  expect(await tokenOnPage(page, [tail.slice(0, 26), tail.slice(26)]), "the cut Markdown preview").toEqual({ text: false, html: false, values: false, copied: false });
});

// PR #127: a revision diff compares the redacted texts. A revision that changes only a token says
// so (the rows would be equal), and one that changes only line endings says that no text changed.
test("a revision that changes only a token says so, and one that changes only line endings says no text changed", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "gate-revisions");
  const hidden = await createTask(state, board, "Token only");
  const endings = await createTask(state, board, "Endings only");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  await rpc(state, "update_item", { item: `${board}#${hidden.item.number}`, description: `Key ${shown.seed(`bat_${"r7".repeat(26)}`)} today.` });
  await rpc(state, "update_item", { item: `${board}#${hidden.item.number}`, description: `Key ${shown.seed(`bat_${"s2".repeat(26)}`)} today.` });
  await rpc(state, "update_item", { item: `${board}#${endings.item.number}`, description: "line one\r\nline two" });
  await rpc(state, "update_item", { item: `${board}#${endings.item.number}`, description: "line one\nline two" });
  await shown.install(page);
  await authorize(page, state);
  const note = async (number: number): Promise<string> => {
    await page.goto(`${boardUrl(state, board)}/i/${number}`);
    const panel = page.locator('[data-testid="item-panel"]');
    await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
    await openFeedGroups(page);
    const edits = panel.locator('[data-testid="history-entry"][data-kind="item_updated"]', { hasText: "description edited" });
    await expect(edits).toHaveCount(2);
    await edits.last().locator('[data-testid="revision-toggle"]').click();
    const shown = edits.last().getByTestId("diff-unchanged");
    await expect(shown).toBeVisible();
    return (await shown.textContent()) ?? "";
  };
  expect(await note(hidden.item.number), "token only").toBe("Only a hidden sign-in token changed.");
  expect(await tokenOnPage(page, ["r7".repeat(26), "s2".repeat(26)]), "the token-only revision").toEqual({ text: false, html: false, values: false, copied: false });
  expect(await note(endings.item.number), "line endings only").toBe("No text changed.");
});

// PR #127 re-check 2: a CRLF inside a link title is one line break, never a blank line, so the
// Markdown cut can't stop inside the title (a broken link would show both halves of the token
// that the whole link joins and redacts).
test("a cut Markdown preview never stops at a CRLF inside a link title", async ({ page }) => {
  const state = readState();
  const tail = "t5".repeat(26);
  const board = await createBoard(state, "gate-md-crlf");
  const task = await createTask(state, board, "CRLF cut");
  const cap = 256 * 1024;
  const early = `bat_${"k7".repeat(26)} `.repeat(20) + "\n\n";
  const filler = "A paragraph of notes.\n\n".repeat(Math.ceil(cap / 23)).slice(0, cap + 170 - early.length);
  // The title's CRLF sits a few characters before the cut point (a short destination).
  const link = `bat_${tail.slice(0, 26)}[${tail.slice(26)}](https://e.t/ "x\r\n${"x ".repeat(100)}") after`;
  const source = early + filler + "\n\n" + link + " ".repeat(2000);
  await upload(state, { item: `${board}#${task.item.number}`, name: "crlf.md", type: "text/markdown" }, Buffer.from(source));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await panel.locator('[data-testid="attachment"]', { hasText: "crlf.md" }).getByTestId("attachment-open").click();
  await expect(page.getByTestId("preview-cut")).toBeVisible();
  await showsText(page.locator('[data-testid="preview-body"]'), "A paragraph of notes.", "contains", "the preview shows the paragraphs before the cut");
  expect(await tokenOnPage(page, [tail.slice(0, 26), tail.slice(26)]), "the cut Markdown preview").toEqual({ text: false, html: false, values: false, copied: false });
});

// PR #127 re-check 2: the test backstop flags a token in text that stops being editable (its
// `contenteditable` set to "false": an attribute change, no new node). Checked on a context of
// its own, whose hits are expected; labels only, never the value.
test("the backstop flags a token in text that stops being editable", async ({ browser }) => {
  const state = readState();
  const context = await browser.newContext();
  const hits = await installBackstop(context);
  const page = await context.newPage();
  await page.goto(state.httpUrl);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  await page.evaluate((t) => {
    const box = document.createElement("div");
    box.setAttribute("contenteditable", "true");
    box.id = "e2e-editable";
    box.textContent = t;
    document.body.append(box);
  }, `bat_${"u4".repeat(26)}`);
  await flagsArrived(page, hits);
  expect(hits.length, "editable text is the viewer's own: not flagged").toBe(0);
  await page.evaluate(() => document.getElementById("e2e-editable")?.setAttribute("contenteditable", "false"));
  await expect.poll(() => hits.length > 0, { message: "flagged once it stops being editable" }).toBe(true);
  await context.close();
});

// The backstop flags each token form the redactor hides, so a regression in any of them fails a test.
// Each form goes in its own element's `title`; the forms are made at run
// time, so no source line holds an invisible character.
test("the backstop flags a token with invisible characters inside, at a hard break or before text on the next line", async ({ browser }) => {
  const state = readState();
  const context = await browser.newContext();
  const hits = await installBackstop(context);
  const page = await context.newPage();
  await page.goto(state.httpUrl);
  await expect(page.locator('[data-testid="unauthorized"]')).toBeVisible();
  const zeroWidth = String.fromCodePoint(0x200b);
  const tail = "u4".repeat(26);
  const [a, b] = [tail.slice(0, 20), tail.slice(20)];
  const forms: Array<[string, string]> = [
    ["a zero-width space between every character", [...`bat_${tail}`].join(zeroWidth)],
    ["one inside and one at an edge, next to a letter", `x${zeroWidth}bat_${a}${zeroWidth}${b}`],
    ["a zero-width space between a hard break's backslash and its line break", `bat_${a}\\${zeroWidth}\n${b}`],
    ["a percent-encoded zero-width space there", `bat_${a}\\%E2%80%8B\n${b}`],
    ["a wrapped token, then text after a quote marker on the next line", `bat_${a}\n${b}\n> x`],
    ["a percent-encoded quote line start", `> bat_${a}\n>%20${b} now`],
    // A quote continuation that an invisible character or an escaped marker starts.
    ["an invisible character before the next line's quote marker", `> bat_${a}\n${zeroWidth}> ${b} now`],
    ["a percent-encoded quote marker on the next line", `> bat_${a}\n%3E ${b} now`],
    ["a percent-encoded invisible character in the next line's continuation", `> bat_${a}\n%E2%80%8B> ${b} now`],
    // An escaped visible character after the continuation is a token character once decoded and normalized (a fullwidth letter): it is counted, never taken as continuation.
    ["an escaped fullwidth letter right after the next line's quote marker", `> bat_${a}\n> ${encodeURIComponent(String.fromCodePoint((b.codePointAt(0) as number) + 0xfee0))}${b.slice(1)} now`],
    // A continuation line that holds only an escaped letter, before the next line break.
    ["an escaped fullwidth letter alone on a continuation line, the rest on the next line", `> bat_${a}\n> ${encodeURIComponent(String.fromCodePoint((b.codePointAt(0) as number) + 0xfee0))}\n${b.slice(1)} now`],
    // An escaped character that normalizes to a quote marker is continuation syntax.
    ["an escaped fullwidth quote marker at the next line's start", `> bat_${a}\n${encodeURIComponent(String.fromCodePoint(0xff1e))} ${b} now`],
    // PR #148 review run 3: a malformed byte next to an encoded zero-width space never keeps it encoded.
    ["a malformed byte, then an encoded zero-width space before a token", `%FF%E2%80%8Bbat_${tail}`],
    // PR #148 review run 4: overlong spellings decode as the redactor decodes them.
    ["an overlong soft hyphen inside a token", `bat_${a}%E0%82%AD${b}`],
    ["an overlong zero-width space at an edge, next to a letter", `x%F0%82%80%8Bbat_${a}%E2%80%8B${b}`],
    // The #148 gate: blanks before a break and Unicode blanks at a line start (Opus F1), U+FFFC (F2), U+2028 and U+2029 (F3).
    ["a blank before the break", `> bat_${a} \n> ${b} now`],
    ["an ideographic space at the next line's start", `> bat_${a}\n>${String.fromCodePoint(0x3000)}${b} now`],
    ["U+FFFC inside a token", `bat_${a}${String.fromCodePoint(0xfffc)}${b}`],
    ["U+2028 inside a token", `bat_${a}${String.fromCodePoint(0x2028)}${b}`],
    ["U+2029 inside a token", `bat_${a}${String.fromCodePoint(0x2029)}${b}`],
    ["two U+2028 inside a token", `bat_${a}${String.fromCodePoint(0x2028, 0x2028)}${b}`],
    // PR #164 review run 2: a blank before U+2028 hangs at the line's end in a browser that breaks there.
    ["a blank before U+2028", `bat_${a} ${String.fromCodePoint(0x2028)}${b}`],
    // PR #148 review run 5: an overlong visible letter after a token stays escaped, so its `%` still ends the token.
    ["a zero-width space inside, then an overlong letter", `bat_${a}${zeroWidth}${b}%E0%81%A1 now`],
    ["a quote-wrapped token, then an overlong digit", `> bat_${a}\n> ${b}%E0%80%B2 now`],
    // The daemon's readings (references, revealed references, NFKC, Markdown marks).
    ["a decimal reference inside a token", `bat_${a}&#${b.charCodeAt(0)};${b.slice(1)}`],
    ["a named reference for the underscore", `bat&lowbar;${tail}`],
    ["an ampersand reference one level more", `bat&amp;lowbar;${tail}`],
    ["a fullwidth token", Array.from(`bat_${tail}`, (char) => String.fromCodePoint((char.codePointAt(0) as number) + 0xfee0)).join("")],
    ["a body split by an intraword underscore", `bat_${a}_${b}`],
    // A later decoding pass joins what an earlier one decoded.
    ["a later pass joins what an earlier one decoded (1)", `bat&%6Cowbar;${tail}`],
    ["a later pass joins what an earlier one decoded (2)", `%&#54;2at_${tail}`],
    ["a later pass joins what an earlier one decoded (3)", `bat%5&#70;${tail}`],
    // An escaped ampersand starts a reference that step 3 reads.
    ["an escaped ampersand before a name", `bat%26lowbar;${tail}`],
    // A character as written that NFKC expands ends a token too.
    ["a care-of sign after the token", `bat&lowbar;${tail}${String.fromCodePoint(0x2105)} now`],
    ["a ligature after the token", `bat&lowbar;${tail}${String.fromCodePoint(0xfb01)} now`],
    // The #164 gate (Opus Q4 and N1): the last byte of an encoded combining mark shows its `%` before `bat_`, and an escape of a letter right after a token shows its `%`.
    ["an encoded combining mark's last byte before a token, an encoded invisible character inside", `x%D6%bat_${a}%E2%80%8B${b}`],
    ["an escape of a letter right after a token", `bat_${tail}%41 now`],
  ];
  // Soft: each form reports on its own.
  const soft = expect.configure({ soft: true, timeout: 2_000 });
  for (const [label, form] of forms) {
    const before = hits.length;
    await page.evaluate((value) => {
      const box = document.createElement("span");
      box.setAttribute("title", value);
      document.body.append(box);
    }, form);
    await soft.poll(() => hits.length > before, { message: label }).toBe(true);
  }
  // G6 (the token gate): mixed encodings, a clipboard
  // write, a copy event's data, and a split token that a timer removes
  // before a check in a later task. Inputs from `testForms.ts`; ids only.
  for (const id of ["G1a", "G1b", "G1c"] as const) {
    const before = hits.length;
    await page.evaluate((value) => {
      const box = document.createElement("span");
      box.setAttribute("title", value);
      document.body.append(box);
    }, gateForm(id, seededBody(7)));
    await soft.poll(() => hits.length > before, { message: `G6 ${id}` }).toBe(true);
  }
  const clipBefore = hits.length;
  await page.evaluate((value) => navigator.clipboard?.writeText(value).catch(() => undefined), gateForm("G3", seededBody(8)));
  await soft.poll(() => hits.slice(clipBefore).includes("clipboard"), { message: "G6 clipboard" }).toBe(true);
  // G2-7: a decoded backslash before the underscore, in an attribute and on the clipboard (the hit's label is checked).
  const g27Before = hits.length;
  await page.evaluate((value) => {
    const box = document.createElement("span");
    box.setAttribute("title", value);
    document.body.append(box);
  }, gate2Form("G2-7", seededBody(12)));
  await soft.poll(() => hits.length > g27Before, { message: "G2-7 attribute" }).toBe(true);
  const g27Clip = hits.length;
  await page.evaluate((value) => navigator.clipboard?.writeText(value).catch(() => undefined), gate2Form("G2-7", seededBody(13)));
  await soft.poll(() => hits.slice(g27Clip).includes("clipboard"), { message: "G2-7 clipboard" }).toBe(true);
  const copyBefore = hits.length;
  await page.evaluate((value) => new DataTransfer().setData("text/plain", value), gateForm("G3", seededBody(9)));
  await soft.poll(() => hits.length > copyBefore, { message: "G6 copy data" }).toBe(true);
  const briefBefore = hits.length;
  await page.evaluate((value) => {
    const box = document.createElement("p");
    // Queued first, so it runs before any timer the observer queues.
    setTimeout(() => box.remove(), 0);
    for (const text of [value.slice(0, 30), value.slice(30)]) box.append(Object.assign(document.createElement("span"), { textContent: text }));
    document.body.append(box);
  }, gateForm("G3", seededBody(10)));
  await soft.poll(() => hits.length > briefBefore, { message: "G6 split token removed at once" }).toBe(true);
  // A change that only removes nodes (a separator between two text
  // parts) can join a token; the joined text is checked again.
  const removedBefore = hits.length;
  await page.evaluate(async (value) => {
    const box = document.createElement("p");
    const separator = Object.assign(document.createElement("span"), { textContent: " " });
    box.append(value.slice(0, 30), separator, value.slice(30));
    document.body.append(box);
    await new Promise((resolve) => setTimeout(resolve, 50));
    separator.remove();
  }, gateForm("G3", seededBody(14)));
  await soft.poll(() => hits.length > removedBefore, { message: "a removed separator joins a token" }).toBe(true);
  // The #148 gate (Codex 1): a code span holding a token split by invisible
  // characters, next to text, is flagged in the text joined across elements.
  const joinedBefore = hits.length;
  await page.evaluate(([x, y, z]) => {
    const box = document.createElement("p");
    for (const [tag, text] of [["span", "see"], ["code", x], ["span", `${y}${z}`]] as const) {
      const node = document.createElement(tag);
      node.textContent = text;
      box.append(node);
    }
    box.id = "e2e-joined";
    document.body.append(box);
  }, [`ba${zeroWidth}t_${a.slice(0, 13)}${b.slice(0, 13)}`, zeroWidth, tail.slice(26)]);
  await soft.poll(() => hits.length > joinedBefore, { message: "a code span holding a token split by invisible characters" }).toBe(true);
  // Taken away, so the page's joined text holds no token before the next case.
  await page.evaluate(() => new Promise<void>((resolve) => {
    document.getElementById("e2e-joined")?.remove();
    setTimeout(resolve, 0);
  }));
  // PR #164 review run 1: an escape split across two text nodes decodes only in the text joined as written.
  await page.evaluate(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));
  const splitBefore = hits.length;
  await page.evaluate(([x, y]) => {
    const box = document.createElement("p");
    for (const text of [x, y]) {
      const node = document.createElement("span");
      node.textContent = text;
      box.append(node);
    }
    box.id = "e2e-split";
    document.body.append(box);
  }, [`bat_${a}%E2%8`, `0%8B${b}`]);
  await soft.poll(() => hits.length > splitBefore, { message: "an escape split across two text nodes" }).toBe(true);
  await page.evaluate(() => new Promise<void>((resolve) => {
    document.getElementById("e2e-split")?.remove();
    setTimeout(() => setTimeout(resolve, 0), 0);
  }));
  // PR #164 review run 2: a token that needs both a node's edge (after `see`) and an escape split across the next two nodes.
  const bothBefore = hits.length;
  await page.evaluate(([x, y, z]) => {
    const box = document.createElement("p");
    for (const text of [x, y, z]) {
      const node = document.createElement("span");
      node.textContent = text;
      box.append(node);
    }
    box.id = "e2e-both";
    document.body.append(box);
  }, ["see", `bat_${a}%E2%8`, `0%8B${b}`]);
  await soft.poll(() => hits.length > bothBefore, { message: "a node's edge and an escape split across nodes" }).toBe(true);
  await page.evaluate(() => new Promise<void>((resolve) => {
    document.getElementById("e2e-both")?.remove();
    setTimeout(() => setTimeout(resolve, 0), 0);
  }));
  // PR #164 review run 3: a node after a whole ASCII escape still gets its edge, and an empty text node inside a split escape keeps it whole.
  const nodeCases: Array<[string, string[]]> = [
    ["a node after a whole ASCII escape, then an encoded token start across two nodes", ["x%41", `%62at_${tail.slice(0, 26)}`, tail.slice(26)]],
    ["an empty text node inside a split escape", ["see", `bat_${a}%E2%8`, "", `0%8B${b}`]],
    // PR #164 review run 4: an escape that a node ends inside, then a token across the next two nodes.
    ["an incomplete invisible escape, then a token across two nodes", ["x%E2%80%8", `bat_${tail.slice(0, 26)}`, tail.slice(26)]],
    ["a visible escape split before a token across two nodes", ["see%c3%a", `bat_${tail.slice(0, 26)}`, tail.slice(26)]],
    // Split escapes that need opposite readings (the #164 gate's forms A and B, and a last character split out of an escape).
    ["form A: an incomplete escape, then a node with a split escape", ["x%E2%80%8", "ba%7", `4_${tail}`]],
    ["form B: a node that starts inside an escape, and a split invisible escape", ["x%6", `bat_${tail.slice(0, 26)}%E2%8`, `0%8B${tail.slice(26)}`]],
    ["an incomplete invisible escape, then a last character split out of an escape", ["x%E2%80%8", `bat_${tail.slice(0, 51)}%3`, "2"]],
    ["an incomplete ASCII escape, then a last character split out of an escape", ["%6", `bat_${tail.slice(0, 51)}%3`, "2"]],
    // The same rule for references (a node that starts inside `&#xba`, a reference split later).
    ["a node inside a hex reference, then a split reference for the t", ["x&#x", "ba&#11", `6;_${tail}`]],
    ["a node inside a hex reference, and a split named zero-width space", ["x&#x", `bat_${tail.slice(0, 26)}&Zero`, `WidthSpace;${tail.slice(26)}`]],
    ["a node inside a hex reference, then a last character split out of a reference", ["x&#x", `bat_${tail.slice(0, 51)}&#5`, "0;"]],
    ["a node inside a hex reference, then a split revealed reference", ["x&#x", "bat%26low", `bar%3B${tail}`]],
  ];
  for (const [label, texts] of nodeCases) {
    const before = hits.length;
    await page.evaluate((list) => {
      const box = document.createElement("p");
      for (const text of list) box.append(text === "" ? document.createTextNode("") : Object.assign(document.createElement("span"), { textContent: text }));
      box.id = "e2e-nodes";
      document.body.append(box);
    }, texts);
    await soft.poll(() => hits.length > before, { message: label }).toBe(true);
    await page.evaluate(() => new Promise<void>((resolve) => {
      document.getElementById("e2e-nodes")?.remove();
      setTimeout(() => setTimeout(resolve, 0), 0);
    }));
  }
  // The #148 gate (Opus F5): `%25` and an escape after it need a second round
  // of escapes, a named limit that the redactor shows. The backstop is
  // stricter on purpose (gate G6): it reads every construct every way, so
  // it flags this text.
  const percentBefore = hits.length;
  await page.evaluate((value) => {
    const box = document.createElement("span");
    box.setAttribute("title", value);
    document.body.append(box);
    // Two timer turns: the observer's checks (its joined check is a timer of its own) run first.
    return new Promise<void>((resolve) => setTimeout(() => setTimeout(resolve, 0), 0));
  }, `ba%25E2%80%8Bt_${tail}`);
  expect(hits.length, "the stricter backstop flags an escaped percent sign before an escape").toBeGreaterThan(percentBefore);
  // PR #148 review run 3: 40 marked characters that are no token are checked
  // in linear time; an ambiguous pattern took 2^40 steps and froze the page.
  // The round trip waits for the observer and the joined check.
  const marked = `bat_${"m".concat(String.fromCodePoint(0x332)).repeat(40)}!`;
  const settled = page.evaluate((value) => {
    const box = document.createElement("span");
    box.setAttribute("title", value);
    box.textContent = value;
    document.body.append(box);
    return new Promise<boolean>((resolve) => setTimeout(() => resolve(true), 0));
  }, marked);
  expect(await Promise.race([settled, new Promise<boolean>((resolve) => setTimeout(() => resolve(false), 10_000))]), "the backstop checks marked text that is no token at once").toBe(true);
  await context.close();
});

// The feed's net view names the actor of a folded run: an agent name
// in the shape of a sign-in token shows redacted there, as in every history row.
test("the feed's no-net-change row and actor badges show no token in an agent name", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-net");
  const alphabet = "abcdefghijklmnopqrstuvwxyz234567";
  const tail = Array.from(randomBytes(52), (byte) => alphabet[byte % 32]).join("");
  // boardd refuses a token in caller text: it stores seeds, and the page gets the tokens.
  const shown = new Shown();
  const handle = shown.seed(`bat_${tail}`);
  const agent = await registerAgent(state.socket, handle, "agent");
  await joinBoard(state, board, agent);
  const created = await createTask(state, board, "Net change");
  const item = `${board}#${created.item.number}`;
  await rpc(state, "add_comment", { item, body: "Start." });
  await rpc(state, "update_item", { item, priority: "high" }, agent);
  await rpc(state, "update_item", { item, priority: "none" }, agent);
  await rpc(state, "add_comment", { item, body: "Done." });
  // A delegate of that agent: its actor badge names the parent ("delegate of @…"), redacted too.
  const delegate = (await adminRpc(state.socket, "register_agent", { name: uniqueSlug("token-net-child"), kind: "agent", parent: handle })) as { agent: { id: string; name: string }; token: string };
  await joinBoard(state, board, delegate);
  await rpc(state, "add_comment", { item, body: "From the delegate." }, delegate);
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${created.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await openFeedGroups(page);
  await panel.getByTestId("feed-group-net").check();
  await expect(panel.getByTestId("feed-noop")).toContainText("made no net change to priority");
  await expect(panel.locator('[data-testid="comment"]').filter({ hasText: "From the delegate." }).getByTestId("actor-tag")).toContainText("delegate of @");
  const leaked = await page.evaluate((secret) => ({ text: document.body.innerText.includes(secret), html: document.documentElement.outerHTML.includes(secret) }), tail);
  expect(leaked, "a token-shaped agent name").toEqual({ text: false, html: false });
});

// The Sub-tasks block labels each row's controls with agent-written names (a status, an
// owner, a title): a board-format token in a child's status name shows nowhere in its markup.
test("a sub-task row shows no token from its status name, title or owner", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "token-subtasks");
  // boardd refuses a token in caller text: it stores a seed, and the page gets the token.
  const shown = new Shown();
  const token = shown.seed(`bat_${BOARD_TAIL}`);
  const parent = await createTask(state, board, "Parent");
  const ref = `${board}#${parent.item.number}`;
  await rpc(state, "create_status", { board, kind: "task", name: `Hold ${token}`, category: "blocked" });
  const kid = (await rpc(state, "create_item", { board, kind: "task", title: `Kid ${token}`, parent: ref })).item;
  await rpc(state, "move_item", { item: kid.id, to: { status: `Hold ${token}` } });
  await shown.install(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${parent.item.number}`);
  const block = page.locator('[data-testid="subtasks-section"]');
  await expect(block.locator('[data-testid="subtask-row"]')).toHaveCount(1, { timeout: 15_000 });
  // Booleans only: a failing assertion must never print the token.
  expect(await block.evaluate((el, secret) => el.outerHTML.includes(secret), BOARD_TAIL), "the block's markup carries no token").toBe(false);
  expect(await block.evaluate((el, secret) => el.innerText.includes(secret), BOARD_TAIL), "the block's text carries no token").toBe(false);
});

// Boardd refuses a write that would store an agent token in
// caller text. Over the API: `invalid_request`, not retryable, reason
// `token_in_text` and the field's path, with no part of the text in the
// error, and nothing written. Booleans and codes only.
test("the daemon refuses a token-shaped task title and comment: token_in_text, the field path and no text", async () => {
  const state = readState();
  const board = await createBoard(state, "token-refused");
  const task = await createTask(state, board, "Clean target");
  const item = `${board}#${task.item.number}`;
  const marker = "e2e-marker-text";
  const cases: Array<[string, Record<string, unknown>, string]> = [
    ["create_item", { board, kind: "task", title: `${marker} bat_${BOARD_TAIL}` }, "title"],
    ["add_comment", { item, body: `${marker} bat%5F${BOARD_TAIL}` }, "body"],
  ];
  for (const [method, params, field] of cases) {
    const response = await fetch(`${state.httpUrl}/api/v1/rpc`, {
      method: "POST",
      headers: { Authorization: `Bearer ${state.token}`, "Board-Protocol": PROTOCOL, "Content-Type": "application/json" },
      body: JSON.stringify({ method, params }),
    });
    const text = await response.text();
    const error = (JSON.parse(text) as { error?: { code?: string; retryable?: boolean; details?: { reason?: string; field?: string } } }).error;
    expect([response.status, error?.code, error?.retryable, error?.details?.reason, error?.details?.field], method).toEqual([400, "invalid_request", false, "token_in_text", field]);
    expect([text.includes(marker), text.includes(BOARD_TAIL.slice(0, 12)), text.includes(BOARD_TAIL.slice(-12))], `${method}: no text in the error`).toEqual([false, false, false]);
  }
  const listed = await rpc(state, "list_items", { board, kind: "task" });
  expect((listed.items as unknown[]).length, "no task was created").toBe(1);
  expect(((await rpc(state, "list_comments", { item })).items as unknown[]).length, "no comment was added").toBe(0);
});

// A comment with a token, sent from the panel's composer,
// goes out as written; the daemon's refusal shows in the panel with what to
// do, the draft stays, and no comment appears. (The check before sending,
// and the error under the composer, are PR 2.) The composer is read-only
// while it posts, so for that moment the viewer's own draft is page text,
// which the backstop flags; nothing else on the page holds the token.
test("a comment with a token shows the daemon's refusal in the panel, keeps the draft and posts nothing", async ({ page, tokenBackstop }) => {
  const state = readState();
  const board = await createBoard(state, "token-composer");
  const task = await createTask(state, board, "Compose");
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${task.item.number}`);
  const panel = page.locator('[data-testid="item-panel"]');
  await expect(panel).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  const box = panel.locator('[data-testid="comment-text"]');
  await box.click();
  const text = `Deploy with bat_${BOARD_TAIL} now`;
  await page.keyboard.insertText(text);
  const sent = page.waitForRequest((r) => r.url().endsWith("/api/v1/rpc") && (r.postDataJSON() as { method?: string } | null)?.method === "add_comment");
  await flagsArrived(page, tokenBackstop);
  expect(tokenBackstop.length, "no token on the page before the post").toBe(0);
  await panel.locator('[data-testid="comment-post"]').click();
  expect(((await sent).postDataJSON() as { params: { body: string } }).params.body === text, "the comment goes out as written").toBe(true);
  const notice = panel.getByTestId("item-notice");
  await expect(notice).toBeVisible();
  expect(await notice.evaluate((el) => /holds an agent token/.test(el.textContent ?? "") && /rotate-token/.test(el.textContent ?? "")), "the refusal says what to do").toBe(true);
  expect(await box.evaluate((el, tail) => (el.textContent ?? "").includes(tail), BOARD_TAIL), "the draft stays").toBe(true);
  await expect(panel.locator('[data-testid="comment"]')).toHaveCount(0);
  expect(((await rpc(state, "list_comments", { item: `${board}#${task.item.number}` })).items as unknown[]).length, "no comment was added").toBe(0);
  // Outside the composer (the notice included), the page holds no part of the token.
  const outside = await page.evaluate((tail) => {
    const copy = document.body.cloneNode(true) as HTMLElement;
    copy.querySelectorAll('[data-testid="comment-text"]').forEach((el) => el.remove());
    return { text: (copy.textContent ?? "").includes(tail.slice(0, 20)), html: copy.outerHTML.includes(tail.slice(0, 20)) };
  }, BOARD_TAIL);
  expect(outside, "the page outside the composer").toEqual({ text: false, html: false });
  // The read-only composer's draft while it posted, and only that (labels only).
  expect(tokenBackstop.every((where) => where === "text" || where === "text joined across elements"), "the backstop's hits are the composer's text").toBe(true);
  tokenBackstop.splice(0);
});

test("the Waiting on you view hides sensitive text in row labels", async ({ page, tokenBackstop }) => {
  const state = readState();
  const slug = BOARD_TAIL.slice(12);
  await rpc(state, "create_board", { slug, name: "E2E split row" }).catch(() => undefined);
  const viewer = await newAgent(state, "split-row-viewer", "human");
  const asker = await newAgent(state, "split-row-asker");
  await joinBoard(state, slug, asker);
  await joinBoard(state, slug, viewer);
  const created = await createTask(state, slug, `Rotate bat_${BOARD_TAIL.slice(0, 12)}`);
  const plainRef = `${slug}#${created.item.number}`;
  await rpc(state, "set_waiting", { item: plainRef, agent: viewer.agent.name, question: "Done?" }, asker);
  const structured = await createTask(state, slug, "Choose the next step");
  const structuredRef = `${slug}#${structured.item.number}`;
  const questions = [{ id: "next", header: "Next step", question: "Proceed?", options: [{ label: "Yes" }, { label: "No" }] }];
  await rpc(state, "set_waiting", { item: structuredRef, agent: viewer.agent.name, question: "Next step?", questions }, asker);
  await authorize(page, state, viewer);
  await page.goto(`${state.httpUrl}/#/waiting`);
  const rows = page.getByTestId("waiting-row");
  await expect(rows).toHaveCount(2);
  const labels = page.locator(`[data-testid="waiting-row"][data-ref="${plainRef}"] .waiting-row-line`).first();
  expect(await labels.evaluate((el) => (el.textContent ?? "").includes(" · ")), "the split row keeps a visible boundary in its text").toBe(true);
  for (const [ref, hasCount] of [[plainRef, false], [structuredRef, true]] as const) {
    const row = page.locator(`[data-testid="waiting-row"][data-ref="${ref}"]`);
    const metadata = row.locator(".waiting-row-line").last();
    const boundaries = await metadata.evaluate((el, counted) => {
      const asker = el.querySelector(".waiting-row-asker")?.textContent ?? "";
      const count = el.querySelector(".waiting-row-mark")?.textContent ?? "";
      const age = (el.querySelector(".waiting-row-age")?.textContent ?? "").replace(/^ · /, "");
      const fields = counted ? [asker, count, age] : [asker, age];
      return fields.every(Boolean) && Boolean(count) === counted && el.textContent?.replace(/\s+/g, " ").trim() === fields.join(" · ");
    }, hasCount);
    expect(boundaries, `the metadata has literal boundaries ${hasCount ? "with" : "without"} a question count`).toBe(true);
  }
  await expect(page.locator('[data-testid="waiting-pane"] [data-testid="item-panel"]')).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  await page.getByTestId("waiting-toggle").click();
  await expect(page.getByTestId("waiting-entry")).toHaveCount(2);
  const quickBoundaries = await page.getByTestId("waiting-entry").evaluateAll((entries) => entries.every((entry) => {
    const [head, meta, question] = Array.from(entry.children);
    return head?.textContent?.includes(" · ") && meta?.textContent?.includes(" · ") &&
      entry.textContent?.includes(`${head.textContent}\n\n${meta.textContent}\n\n${question?.textContent}`);
  }));
  expect(quickBoundaries, "the quick view separates the title, asker, age and question blocks").toBe(true);
  expect(await tokenOnPage(page, [`bat_${BOARD_TAIL}`]), "the view").toEqual({ text: false, html: false, values: false, copied: false });
  expect(tokenBackstop, "no token shape on the page, text joined across elements included").toEqual([]);
});

test("unified board names and list row links redact token-shaped text", async ({ browser }) => {
  const state = readState();
  const prefix = ["b", "a", "t", "_"].join("");
  const body = seededBody(0x4601, 52);
  const synthetic = `${prefix}${body}`;
  const shown = new Shown();
  const slug = await createBoard(state, "ul-egress", { name: `Unified ${shown.seed(synthetic)}` });
  const task = await createTask(state, slug, "Unified list row link task", { status: "Queued" });

  const context = await browser.newContext();
  const hits = await installBackstop(context);
  try {
    const page = await context.newPage();
    await shown.install(page);
    await authorize(page, state);
    // Disable server filtering and abort the fuzzy filter chunk so rows stay
    // mounted while the search field holds the token.
    await page.route("**/api/v1/hello", async (route) => {
      const response = await route.fetch();
      const welcome = await response.json();
      welcome.manifest.features = welcome.manifest.features.filter((name: string) => name !== "query");
      await route.fulfill({ response, json: welcome });
    });
    await page.route("**/assets/filter-*.js", (route) => route.abort());

    await page.goto(`${state.httpUrl}/#/unified`);
    await expect(page.getByTestId("unified")).toBeVisible();
    await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live", { timeout: 10_000 });

    await page.getByTestId("board-filter-toggle").click();
    const menu = page.locator('[data-testid="board-filter-menu"] [role="menu"]');
    // Type the slug so the menu filters the inventory before it caps the rows.
    await menu.focus();
    await page.keyboard.type(slug);
    const board = menu.locator(`[role="menuitemcheckbox"][data-board="${slug}"]`);
    const redacted = `Unified ${prefix}…`;
    await expect.poll(async () => (await board.locator(".ui-menu-label").textContent()) === redacted).toBe(true);
    await expect.poll(async () => (await board.getAttribute("title")) === `${redacted} (${slug})`).toBe(true);
    await board.click();
    // The first Escape clears the menu filter. The second closes the menu.
    await page.keyboard.press("Escape");
    await page.keyboard.press("Escape");

    const piece = body.slice(0, 20);
    await page.getByTestId("board-search").fill(synthetic);
    await page.getByTestId("view-toggle").getByRole("button", { name: /^List/ }).click();

    const row = page.locator(`a.grouped-row[data-task="${task.item.id}"]`);
    await expect(row).toBeVisible();
    await expect(row).toHaveAccessibleName(/Queued Unified list row link task/);
    await expect.poll(async () => (await row.getAttribute("href")) ?? "").toContain("?q=");
    const href = (await row.getAttribute("href")) ?? "";
    expect(href.includes(piece), "row href holds no raw token").toBe(false);
    expect(decodeURIComponent(href).includes(piece), "decoded row href holds no token").toBe(false);

    // Create a task whose title and label hold two halves of a token-shaped string
    // while List is active, so row text stays separated without depending on Board cards.
    const splitBody = seededBody(0x4602, 52);
    const splitFirst = `${prefix}${splitBody.slice(0, 12)}`;
    const splitSecond = splitBody.slice(12);
    const splitFull = `${splitFirst}${splitSecond}`;
    await rpc(state, "create_label", { board: slug, name: splitSecond });
    const splitTask = await createTask(state, slug, `Unified list row ${splitFirst}`, {
      status: "Queued",
      labels: [splitSecond],
    });
    const splitRow = page.locator(`a.grouped-row[data-task="${splitTask.item.id}"]`);
    await expect(splitRow).toBeVisible({ timeout: 10_000 });
    await expect(splitRow.locator(".grouped-labels .label")).toHaveText(splitSecond);
    const rowText = await splitRow.evaluate((el) => el.textContent ?? "");
    expect(rowText.includes(splitFull), "adjacent row fields stay separated in textContent").toBe(false);
    expect(rowText.includes(`${splitFirst} ${splitSecond}`), "row text keeps a space between title and label").toBe(true);

    // Wrapped credential across title and status note is masked across both fields.
    const titleNoteBody = seededBody(0x4603, 52);
    const titleFirst = `${prefix}${titleNoteBody.slice(0, 12)}`;
    const noteTail = `%0A${titleNoteBody.slice(12)}`;
    await rpc(state, "create_status", { board: slug, kind: "task", name: noteTail, category: "queued" });
    const titleNoteTask = await createTask(state, slug, `Wrap ${titleFirst}`, { status: noteTail });
    const titleNoteRow = page.locator(`a.grouped-row[data-task="${titleNoteTask.item.id}"]`);
    await expect(titleNoteRow).toBeVisible({ timeout: 10_000 });
    await expect(titleNoteRow.locator(".grouped-title")).toContainText("Wrap bat_");
    const titleNoteText = await titleNoteRow.evaluate((el) => el.textContent ?? "");
    expect(titleNoteText.includes(titleNoteBody.slice(12)), "title and status note mask wrapped values").toBe(false);

    // Wrapped credential across status note and label name is masked across both fields.
    const noteLabelBody = seededBody(0x4604, 52);
    const noteFirst = `Step ${prefix}${noteLabelBody.slice(0, 12)}`;
    const labelTail = `%0A${noteLabelBody.slice(12)}`;
    await rpc(state, "create_status", { board: slug, kind: "task", name: noteFirst, category: "active" });
    await rpc(state, "create_label", { board: slug, name: labelTail });
    const noteLabelTask = await createTask(state, slug, "Status label item", { status: noteFirst, labels: [labelTail] });
    const noteLabelRow = page.locator(`a.grouped-row[data-task="${noteLabelTask.item.id}"]`);
    await expect(noteLabelRow).toBeVisible({ timeout: 10_000 });
    await expect(noteLabelRow.getByTestId("status-note")).toContainText("Step bat_");
    const noteLabelText = await noteLabelRow.evaluate((el) => el.textContent ?? "");
    expect(noteLabelText.includes(noteLabelBody.slice(12)), "status note and label mask wrapped values").toBe(false);

    const statusTitleBody = seededBody(0x4605, 52);
    const statusName = `Status ${prefix}${statusTitleBody.slice(0, 12)}`;
    const statusTitle = `%0A${statusTitleBody.slice(12)} Row title`;
    await rpc(state, "create_status", { board: slug, kind: "task", name: statusName, category: "queued" });
    const statusTitleTask = await createTask(state, slug, statusTitle, { status: statusName });
    const statusTitleRow = page.locator(`a.grouped-row[data-task="${statusTitleTask.item.id}"]`);
    await expect(statusTitleRow).toHaveAccessibleName(/Row title Status bat_/);

    // Board List puts the custom status before the title in the shared row.
    // Open List directly; the cards from the earlier checks do not render.
    await page.evaluate((id: string) => localStorage.setItem(`board.view.${id}`, JSON.stringify({ list: true })), statusTitleTask.item.board_id);
    await page.clock.setFixedTime(statusTitleTask.item.updated_at);
    await openBoard(page, state, slug);
    await expect(statusTitleRow).toBeVisible();
    const wrappedName = page.getByRole("link", { name: `${statusName} ${statusTitle}` });
    expect(await statusTitleRow.and(wrappedName).count(), "The row link name contains a wrapped value").toBe(0);
    // Exact names are checked on the Board list only.
    const maskedName = page.getByRole("link", {
      name: `#${statusTitleTask.item.number} Status bat_… Row title just now`,
      exact: true,
    });
    await expect(statusTitleRow.and(maskedName)).toHaveCount(1);

    await flagsArrived(page, hits);
    expect(hits.filter((where) => where !== "value of input"), "no backstop hit outside the search field").toEqual([]);
  } finally {
    await quietRoutes(context);
    await context.close();
  }
});

test("board filter module failures show a generic notice with Retry", async ({ page }) => {
  const state = readState();
  const message = "Filter module test error";
  await page.route("**/assets/boardFilter-*.js", (route) => route.fulfill({
    contentType: "text/javascript",
    body: `throw new Error(${JSON.stringify(message)});`,
  }));
  await openBoard(page, state, await createBoard(state, "filter-module"));
  await page.getByTestId("board-search").fill("needle");
  await expect(page.getByTestId("filter-load-error")).toHaveText("Could not load the filter. Retry");
  await expect(page.getByText(message)).toHaveCount(0);
});

test("unified list server-mode filter notices redact token-shaped error messages", async ({ browser }) => {
  const state = readState();
  const prefix = ["b", "a", "t", "_"].join("");
  const errorBody = seededBody(0x4710, 52);
  const synthetic = `${prefix}${errorBody}`;
  const piece = errorBody.slice(0, 20);
  const slug = await createBoard(state, "ul-server-rdt");

  const context = await browser.newContext();
  const hits = await installBackstop(context);
  try {
    const page = await context.newPage();
    await authorize(page, state);

    await page.route("**/api/v1/rpc", async (route) => {
      const method = route.request().postDataJSON()?.method;
      // Render only this board so other tests' fixtures cannot reach the backstop.
      if (method === "list_boards") {
        const response = await route.fetch();
        const json = await response.json();
        json.result.items = json.result.items.filter((board: { slug: string }) => board.slug === slug);
        return route.fulfill({ response, json });
      }
      if (method === "query_items") {
        await route.fulfill({
          status: 400,
          contentType: "application/json",
          body: JSON.stringify({ error: { code: "invalid_filter", message: `invalid filter: ${synthetic}` } }),
        });
        return;
      }
      await route.continue();
    });

    await page.goto(`${state.httpUrl}/#/unified`);
    await expect(page.getByTestId("unified")).toBeVisible();
    await expect(page.getByTestId("connection")).toHaveAttribute("data-state", "live", { timeout: 10_000 });

    await page.getByTestId("board-filter-toggle").click();
    const menu = page.locator('[data-testid="board-filter-menu"] [role="menu"]');
    await menu.locator(`[role="menuitemcheckbox"][data-board="${slug}"]`).click();
    await page.keyboard.press("Escape");

    await page.getByTestId("board-search").fill(synthetic);
    await page.getByTestId("view-toggle").getByRole("button", { name: /^List/ }).click();

    // Wait for both the inline filter error banner and the redacted notice toast to appear.
    await expect(page.getByTestId("filter-error")).toBeVisible({ timeout: 10_000 });
    const redactedNotice = page.locator("[role='alert'], [role='status']").filter({ hasText: "invalid filter:" });
    await expect(redactedNotice.first()).toBeVisible({ timeout: 5_000 });
    const noticeText = await redactedNotice.first().innerText();
    expect(noticeText.includes(prefix), "redacted notice keeps token prefix marker").toBe(true);
    expect(noticeText.includes(piece), "redacted notice strips raw token body").toBe(false);

    // No notice or alert may contain the raw token piece.
    const alertTexts = await page.locator("[role='alert'], [role='status']").allInnerTexts();
    for (const text of alertTexts) {
      expect(text.includes(piece), "server-mode alert holds no raw token piece").toBe(false);
    }
    // The page body text must not contain the raw token piece (covers toasts from onNotice).
    const pageText = await page.evaluate(() => document.body.innerText);
    expect(pageText.includes(piece), "page text holds no raw token piece after server filter error").toBe(false);

    expect(await tokenOnPage(page, [`bat_${BOARD_TAIL}`]), "the view").toEqual({ text: false, html: false, values: false, copied: false });
    await flagsArrived(page, hits);
    expect(hits.filter((where) => where !== "value of input"), "no backstop hit in server filter error mode").toEqual([]);
  } finally {
    await quietRoutes(context);
    await context.close();
  }
});

test("a reference to an unreadable board omits its appearance", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "delivery", { name: "Delivery" });
  const other = await createBoard(state, "operations", { name: "Operations" });
  const { item } = await createTask(state, board, "Prepare release");
  const { item: peer } = await createTask(state, other, "Prepare cluster");
  await rpc(state, "update_board", { board: other, icon: "rocket", color: "#12ab34" });
  await rpc(state, "relate_items", { a: item.id, b: peer.id });
  await page.route("**/api/v1/rpc", async (route) => {
    const { method, params } = route.request().postDataJSON();
    if (method === "get_board" && params.board === peer.board_id) {
      return route.fulfill({ status: 404, json: { ok: false, error: { code: "not_found", message: "Board not found" } } });
    }
    if (method !== "list_boards") return route.fallback();
    const response = await route.fetch();
    const json = await response.json();
    json.result.items = json.result.items.filter((entry: { id: string }) => entry.id !== peer.board_id);
    await route.fulfill({ response, json });
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/${item.number}`);
  const reference = page.getByTestId("rel-link");
  await expect(reference).toHaveText("Another board · Prepare cluster");
  await expect(reference).not.toHaveAccessibleName(new RegExp(other));
  await expect(reference).not.toContainText("Operations");
  await expect(reference.locator("svg")).toHaveCount(1);
});
