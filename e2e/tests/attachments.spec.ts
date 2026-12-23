import { readFileSync } from "node:fs";
import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, holdBoardStream, joinBoard, newAgent, openFeedGroups, readState, rpc, TINY_PNG, upload } from "../helpers";

// File attachments in the item panel (phase 13): upload through the panel,
// list and card count, the preview (an image from a `blob:` URL), a download with
// the bearer header, removal, and another actor's upload arriving live.

const panel = (page: Page) => page.locator('[data-testid="item-panel"]');
const section = (page: Page) => panel(page).locator('[data-testid="attachments-section"]');

test("HTML report: static content, style and tab lifetime", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "disk");
  const item = `${board}#1`;
  await createTask(state, board, "Capacity");
  const html = `<!doctype html><style>td{color:rgb(12,34,56)}</style>
    <table><tbody><tr><td>90</td></tr><tr><td>12</td></tr></tbody></table>
    <button>Sort</button><canvas></canvas><output>Idle</output>
    <script>document.querySelector('button').onclick = () => {
      const rows = document.querySelector('tbody');
      rows.append(rows.firstElementChild);
      const chart = document.querySelector('canvas').getContext('2d');
      chart.fillRect(0,0,+rows.rows[0].textContent,10);
      document.querySelector('output').value = 'Sorted';
    }</script>`;
  await upload(state, { item, name: "disk.html", type: "text/html" }, Buffer.from(html.padEnd(262144)));
  await upload(state, { item, name: "other.txt", type: "text/plain" }, Buffer.from("Notes"));
  const large = Buffer.from(TINY_PNG);
  large.writeUInt32BE(20000, 16);
  const image = (bytes: Buffer) => `data:image/png;base64,${bytes.toString("base64")}`;
  const table = `<table><tr><td>42</td></tr></table><img src="${image(TINY_PNG)}">`;
  const tile = Buffer.from(TINY_PNG);
  tile.writeUInt32BE(5000, 16);
  tile.writeUInt32BE(5000, 20);
  tile.write("acTL", 37);
  tile.writeUInt32BE(2, 41);
  const plot = (bytes: Buffer) => `<style>body{background:url('${image(bytes)}')}</style>`;
  const sourceOnly = {
    details: `<html>${"<div>".repeat(140)}Details${"</div>".repeat(140)}`,
    chart: `<!doctype html><img src="${image(large)}">`,
    plot: `<!doctype html>${plot(large)}`,
    tiles: `<!doctype html>${plot(tile)}<img src="${image(tile)}"><img src="${image(tile)}">`,
    font: `<html><style>@font-face{font-family:sample;src:url(data:font/woff2;base64,d09GMg==)}</style>`,
    audio: `<html><audio src="data:audio/wav;base64,UklGRg=="></audio>`,
    video: `<html><video><source src="data:video/mp4;base64,YWJj"></video>`,
    symbol: `<!doctype html><svg><text id="label">Total</text><use href="#label"/></svg>`,
    refresh: `<!doctype html><meta http-equiv="refresh" content="0;url=/notes${" ".repeat(250 * 1024)}'">`,
  };
  for (const [name, body] of Object.entries({
    ...sourceOnly,
    summary: `<html>${table}`, draft: `<html><p>Summary${table}</p>`,
    labels: `<!doctype html><p><b title="${"x".repeat(200)}">One</p><p>Two</p>`,
  })) {
    await upload(state, { item, name: `${name}.html`, type: "text/html" }, Buffer.from(body));
  }
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const open = section(page).getByTestId("attachment-open").filter({ hasText: "disk.html" });
  const report = page.getByTestId("report");
  const check = page.getByRole("button", { name: "Check for HTML" });
  const guest = report.frameLocator("iframe").frameLocator("iframe");
  const run = report.getByRole("button", { name: "Run scripts" });
  await open.click();
  await expect(page.getByTestId("preview-unavailable")).toBeVisible();
  await expect(check, "HTML report requires an explicit check").toHaveCount(1);
  await check.click();
  await expect(report.frameLocator("iframe").locator("iframe")).toHaveAttribute("sandbox", "");
  await expect(guest.locator("td").first()).toHaveCSS("color", "rgb(12, 34, 56)");
  await guest.getByRole("button").click();
  await expect(guest.locator("output")).toHaveText("Idle");
  await expect(run).toHaveCount(0);
  await report.getByRole("button", { name: "Source" }).click();
  await expect(report.locator("iframe")).toHaveCount(0);
  await expect(report.getByTestId("preview-text")).toContainText("fillRect");
  await report.getByRole("button", { name: "Rendered" }).click();
  await expect(guest.locator("output")).toHaveText("Idle");
  await section(page).getByTestId("attachment-open").filter({ hasText: "other.txt" }).click();
  await expect(page.locator("iframe")).toHaveCount(0);
  await open.click();
  await check.click();
  await expect(guest.locator("output")).toHaveText("Idle");
  await report.getByRole("button", { name: /Rendered/ }).press("Escape");
  await expect(page.getByTestId("attachment-preview")).toHaveCount(0);
  await expect(open).toBeFocused();
  await section(page).getByTestId("attachment-open").filter({ hasText: "summary.html" }).click();
  await check.click();
  await expect(guest.locator("td")).toHaveText("42");
  await expect(guest.locator("img")).toHaveJSProperty("naturalWidth", 1);
  for (const [name, body] of Object.entries(sourceOnly)) {
    await section(page).getByTestId("attachment-open").filter({ hasText: `${name}.html` }).click();
    await check.click();
    await expect(report).toHaveAttribute("data-state", "complex");
    await expect(report.getByRole("status")).toContainText("too complex to show");
    await expect(report.getByTestId("preview-text")).toHaveText(body);
    await expect(page.getByTestId("preview-download")).toBeVisible();
    await expect(report.locator("iframe, button")).toHaveCount(0);
  }
  const limits = await page.evaluateHandle(() => {
    const results: boolean[] = [];
    window.addEventListener("message", event => {
      if (event.origin === "null") event.ports[0]?.addEventListener("message", reply => results.push(reply.data === "limit"), { once: true });
    });
    return results;
  });
  for (const name of ["draft.html", "labels.html"]) {
    await section(page).getByTestId("attachment-open").filter({ hasText: name }).click();
    await check.click();
    await expect(report.getByRole("status")).toContainText("too complex to show");
    await expect(report.locator("iframe, button, pre")).toHaveCount(0);
    await expect(page.getByTestId("preview-download")).toBeVisible();
  }
  expect(await limits.jsonValue()).toEqual([true, true]);
});

test("uses the download header for the saved attachment name", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "download-names");
  await createTask(state, board, "Download files");
  // Chromium adds .txt to an extensionless suggestion for text/plain.
  const cases = [["Résumé.txt", "Résumé.txt"], ["\u2800", "attachment.txt"], ["C:notes.txt", "attachment.txt"]] as const;
  for (const [name] of cases) {
    await upload(state, { item: `${board}#1`, name, type: "text/plain" }, Buffer.from("Notes"));
  }
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const rows = section(page).getByTestId("attachment");
  await expect(rows.getByTestId("attachment-open")).toHaveText(cases.map(([name]) => name));
  for (const [index, [, expected]] of cases.entries()) {
    const [download] = await Promise.all([page.waitForEvent("download"), rows.nth(index).getByTestId("attachment-download").click()]);
    expect(download.suggestedFilename()).toBe(expected);
    expect(readFileSync(await download.path(), "utf8")).toBe("Notes");
  }
});

test("uploads, previews, downloads and removes attachments, live across actors", async ({ page }) => {
  const state = readState();
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(`pageerror: ${error.message}`));
  page.on("console", (message) => {
    if (message.type() === "error") errors.push(`console: ${message.text()}`);
  });
  const board = await createBoard(state, "files");
  await createTask(state, board, "Ship the report");
  const ref = `${board}#1`;

  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 15_000 });
  await expect(panel(page)).toHaveAttribute("data-loaded", "true", { timeout: 10_000 });
  await expect(section(page).locator('[data-testid="attachment-count"]')).toHaveText("0");

  const notes = "release notes\nline two\n";
  await section(page).locator('[data-testid="attachment-input"]').setInputFiles([
    { name: "pixel.png", mimeType: "image/png", buffer: TINY_PNG },
    { name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from(notes) },
  ]);
  const rows = section(page).locator('[data-testid="attachment"]');
  await expect(rows).toHaveCount(2);
  await expect(rows.locator('[data-testid="attachment-open"]')).toHaveText(["pixel.png", "notes.txt"]);
  await expect(rows.nth(0)).toHaveAttribute("data-type", "image/png");
  await expect(section(page).locator('[data-testid="attachment-count"]')).toHaveText("2");
  await expect(page.locator(`article.card[data-ref="${ref}"] [data-attachments]`)).toHaveAttribute("data-attachments", "2");

  // Preview: rasters only, from a blob: URL of an authenticated fetch.
  const opener = rows.nth(0).locator('[data-testid="attachment-open"]');
  await opener.click();
  const dialog = page.locator('[data-testid="attachment-preview"]');
  await expect(dialog.getByRole("tab", { selected: true })).toHaveText("pixel.png");
  const img = dialog.locator('[data-testid="preview-image"]');
  await expect(img).toHaveAttribute("src", /^blob:/);
  await expect.poll(() => img.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth)).toBe(1);
  // Esc closes the preview only (the panel stays) and focus returns to the opener.
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(panel(page)).toBeVisible();
  await expect(opener).toBeFocused();

  // Download: the bytes as uploaded, under the attachment's name.
  const [download] = await Promise.all([page.waitForEvent("download"), rows.nth(1).locator('[data-testid="attachment-download"]').click()]);
  expect(download.suggestedFilename()).toBe("notes.txt");
  const path = await download.path();
  expect(readFileSync(path, "utf8")).toBe(notes);

  // Remove one: the list and both counts drop.
  await rows.nth(0).locator('[data-testid="attachment-remove"]').click();
  await expect(rows).toHaveCount(1);
  await expect(section(page).locator('[data-testid="attachment-count"]')).toHaveText("1");
  await expect(page.locator(`article.card[data-ref="${ref}"] [data-attachments]`)).toHaveAttribute("data-attachments", "1");

  // Another actor's upload arrives through the event stream.
  const other = await newAgent(state, "uploader");
  await joinBoard(state, board, other);
  await upload(state, { item: ref, name: "from-agent.txt", type: "text/plain" }, Buffer.from("hello"), other);
  await expect(rows).toHaveCount(2);
  await expect(rows.nth(1)).toHaveAttribute("data-name", "from-agent.txt");
  // The signed-in human created the board, so as its admin it may remove
  // another agent's upload too (phase 10 roles).
  await expect(rows.nth(1).locator('[data-testid="attachment-remove"]')).toHaveCount(1);
  await expect(section(page).locator('[data-testid="attachment-count"]')).toHaveText("2");
  await expect(page.locator(`article.card[data-ref="${ref}"] [data-attachments]`)).toHaveAttribute("data-attachments", "2");
  await openFeedGroups(page);
  await expect(panel(page).locator('[data-testid="history-entry"][data-kind="attachment_added"]')).toHaveCount(3);
  await expect(panel(page).locator('[data-testid="history-entry"][data-kind="attachment_removed"]')).toContainText("removed the attachment pixel.png");

  expect(errors).toEqual([]);
});

test("attachment folders keep equal file names separate in search, tabs and downloads", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "folders");
  await createTask(state, board, "Compare reports");
  const item = `${board}#1`;
  const path = "a/b/name.txt";
  const nested = await upload(state, { item, name: path, type: "text/plain" }, Buffer.from("nested report"));
  const flat = await upload(state, { item, name: "name.txt", type: "text/plain" }, Buffer.from("root report"));
  await authorize(page, state);
  const address = `${boardUrl(state, board)}/i/1`;
  await page.goto(address);
  const files = section(page);
  await expect(files).toHaveAttribute("data-count", "2");
  const folder = files.getByRole("treeitem", { name: "a", exact: true });
  await expect(folder, "Missing attachment folders").toHaveAttribute("aria-expanded", "false");
  expect(nested.attachment).toMatchObject({ name: "name.txt", path });
  expect(flat.attachment.name).toBe("name.txt");
  expect(flat.attachment).not.toHaveProperty("path");
  await folder.press("ArrowRight");
  await folder.press("ArrowRight");
  const child = files.getByRole("treeitem", { name: "a/b", exact: true });
  await expect(child).toBeFocused();
  await child.press("Enter");
  const leaf = files.getByRole("treeitem", { name: path, exact: true });
  await expect(leaf).toBeVisible();
  await child.press("ArrowLeft");
  await expect(leaf).toHaveCount(0);

  const search = files.getByRole("searchbox", { name: "Search attachments" });
  await search.fill("NAME");
  await expect(leaf).toContainText(path);
  const opener = leaf.getByTestId("attachment-open");
  await leaf.press("Enter");
  const preview = page.getByTestId("attachment-preview");
  const selected = preview.getByRole("tab", { selected: true });
  await expect(selected).toBeFocused();
  await expect(selected).toHaveText("name.txt");
  await expect(selected).toHaveAttribute("title", path);
  await expect(page).toHaveURL(`${address}/a/${nested.attachment.id}`);
  await files.getByRole("treeitem", { name: "name.txt", exact: true }).getByTestId("attachment-open").click();
  await expect(selected).toHaveText("name.txt");
  await expect(selected).toHaveAttribute("title", "name.txt");
  await expect(page).toHaveURL(`${address}/a/${flat.attachment.id}`);
  await opener.click();
  await expect(preview.getByRole("tab")).toHaveCount(2);
  await expect(selected).toHaveAttribute("title", path);
  const [download] = await Promise.all([page.waitForEvent("download"), preview.getByTestId("preview-download").click()]);
  expect(download.suggestedFilename()).toBe("name.txt");
  expect(readFileSync(await download.path(), "utf8")).toBe("nested report");
  await page.keyboard.press("Escape");
  await expect(opener).toBeFocused();
  await expect(page).toHaveURL(address);
  await expect(search).toHaveValue("NAME");
  await page.keyboard.press("Escape");
  await expect(search).toHaveValue("");
  await expect(child).toHaveAttribute("aria-expanded", "false");
  await page.keyboard.press("Escape");
  await expect(panel(page)).toHaveCount(0);
});

test("a stream reset keeps the attachment search and open folders", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "refresh");
  await createTask(state, board, "Read reports");
  const add = (name: string) => upload(state, { item: `${board}#1`, name, type: "text/plain" }, Buffer.from(name));
  await add("reports/one.txt");
  const gap = await holdBoardStream(page);
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const files = section(page);
  const folder = files.getByRole("treeitem", { name: "reports", exact: true });
  const search = files.getByRole("searchbox");
  await folder.press("ArrowRight");
  await search.fill("txt");
  const mount = await panel(page).getAttribute("data-mount");
  const timeline = Number(await panel(page).getAttribute("data-timeline"));
  await add("reports/two.txt");
  gap.end();
  await expect.poll(async () => Number(await panel(page).getAttribute("data-timeline")), { timeout: 15000 }).toBeGreaterThan(timeline);
  await expect(panel(page)).toHaveAttribute("data-mount", mount!);
  await expect(files.getByTestId("attachment-open")).toHaveText(["one.txt", "two.txt"], { timeout: 15000 });
  await expect(search).toHaveValue("txt");
  await expect(search).toBeFocused();
  await search.press("Escape");
  await expect(folder).toHaveAttribute("aria-expanded", "true");
});

test("attachment search finds a path on the next page", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "pages");
  await createTask(state, board, "Read reports");
  for (const name of ["first.txt", "reports/second.txt"]) {
    await upload(state, { item: `${board}#1`, name, type: "text/plain" }, Buffer.from(name));
  }
  await page.route("**/api/v1/rpc", route => {
    const request = route.request().postDataJSON();
    if (request.method !== "list_attachments") return route.fallback();
    request.params.limit = 1;
    return route.continue({ postData: JSON.stringify(request) });
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const files = section(page);
  await expect(files.getByTestId("attachments-more")).toBeVisible();
  await expect(files.getByTestId("attachment-open")).toHaveText("first.txt");
  await files.getByRole("searchbox").fill("reports/");
  await expect(files.getByTestId("attachment-open")).toHaveText("second.txt");
});

test("without attachment.paths a nested file uses only its name", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "flat");
  await createTask(state, board, "Read reports");
  await upload(state, { item: `${board}#1`, name: "reports/one.txt", type: "text/plain" }, Buffer.from("one"));
  await page.route("**/api/v1/hello", async route => {
    const response = await route.fetch();
    const json = await response.json();
    json.manifest.features = json.manifest.features.filter((name: string) => name !== "attachment.paths");
    await route.fulfill({ response, json });
  });
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const files = section(page);
  await expect(files.getByTestId("attachment-open")).toHaveText("one.txt");
  await expect(files.getByRole("tree")).toHaveCount(0);
  await expect(files.getByRole("searchbox")).toHaveCount(0);
  await files.getByTestId("attachment-open").click();
  await expect(page.getByRole("tab", { selected: true })).toHaveAttribute("title", "one.txt");
});

test("CSV preview searches virtual rows and keeps incomplete or invalid files in source", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "csv");
  await createTask(state, board, "Review the export");
  const item = `${board}#1`;
  const comment = await rpc(state, "add_comment", { item, body: "Check the original too." });
  const bad = await upload(state, { item, comment: comment.comment.id, name: "original.csv", type: "text/csv" }, Buffer.from('name,value\n"unfinished'));
  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  const files = section(page);
  const source = "ID,Name,One,Two,Three,Four,Five,Notes\n" + Array.from({ length: 5000 }, (_, index) =>
    `${index},"West, region",1,2,3,4,5,Reviewed by the release team this morning${index === 3000 ? " for Target and Target" : index === 4500 ? " for Target" : ""}`,
  ).join("\n");
  await files.getByTestId("attachment-input").setInputFiles({ name: "export.csv", mimeType: "application/vnd.ms-excel", buffer: Buffer.from(source) });
  const file = files.locator('[data-name="export.csv"]');
  await expect(file).toHaveAttribute("data-type", "text/csv");
  await file.getByTestId("attachment-open").click();
  const body = page.getByTestId("preview-body");
  const table = body.getByRole("table");
  await expect(body.getByTestId("preview-cut")).toBeVisible();
  await expect(table).toHaveCount(0);
  const sheet = /\/assets\/CsvPreview-[^/]+\.css$/;
  await page.route(sheet, route => route.abort(), { times: 1 });
  await body.getByTestId("preview-show-all").click();
  await body.getByTestId("lazy-retry").click();
  await expect(table).toHaveAttribute("aria-rowcount", "5001");
  await expect(table.getByRole("cell", { name: "West, region" }).first()).toBeVisible();
  expect(await table.locator("tr").count()).toBeLessThan(100);
  await expect(body).toBeFocused();
  await page.keyboard.press("Control+f");
  const find = body.getByRole("searchbox", { name: "Find in CSV" });
  await expect(find).toBeFocused();
  await find.fill("target");
  await expect(body.getByRole("status")).toHaveText("1 of 2 cells");
  await expect(table.locator("td.found mark")).toHaveCount(2);
  await expect(body.locator(".csv-match")).toContainText("for Target");
  await expect(body.locator(".csv-match")).toBeInViewport();
  await expect(table.locator('[aria-rowindex="3002"] td').last()).toBeInViewport();
  await find.press("Shift+Enter");
  await expect(body.getByRole("status")).toHaveText("2 of 2 cells");
  await expect(table.locator('[aria-rowindex="4502"] td').last()).toBeInViewport();
  await find.press("Enter");
  await expect(table.locator('[aria-rowindex="3002"] td').last()).toBeInViewport();
  await page.setViewportSize({ width: 390, height: 420 });
  await expect(panel(page)).toHaveAttribute("data-split", "stack");
  const divider = panel(page).getByRole("separator", { name: "Resize preview" });
  await divider.press("Home");
  await expect(divider).toHaveAttribute("aria-valuenow", (await divider.getAttribute("aria-valuemin"))!);
  await find.press("Enter");
  await expect(body.getByRole("status")).toHaveText("2 of 2 cells");
  await expect.poll(() => body.evaluate(element => {
    const cell = element.querySelector("td.found")?.getBoundingClientRect();
    const top = Math.max(element.querySelector(".csv-tools")!.getBoundingClientRect().bottom, element.querySelector("thead")!.getBoundingClientRect().bottom);
    const pane = element.closest('[data-testid="attachment-preview"]')!.getBoundingClientRect();
    return !!cell && cell.top >= Math.max(top, pane.top) && cell.bottom <= Math.min(pane.bottom, element.getBoundingClientRect().top + element.clientHeight);
  })).toBe(true);
  await page.setViewportSize({ width: 1200, height: 720 });
  await expect(table.getByRole("columnheader", { name: "Notes" })).toBeInViewport();
  for (const name of ["Previous", "Next"]) {
    await find.fill("target");
    await body.getByRole("button", { name, exact: true }).press("Escape");
    await expect(find).toHaveValue("");
    await expect(find).toBeFocused();
  }
  const position = () => body.evaluate(element => [element.scrollTop, element.scrollLeft]);
  const saved = await position();
  expect(saved[0]).toBeGreaterThan(0);
  await page.route(`**/${bad.attachment.id}/content`, route => route.abort(), { times: 1 });
  await panel(page).getByTestId("attachment-chip").click();
  await body.getByRole("button", { name: "Retry" }).click();
  await expect(body.getByRole("status")).toHaveText("Invalid CSV quotes. Showing source.");
  await expect(body.getByRole("button", { name: "Table" })).toBeDisabled();
  await expect(body.getByTestId("preview-text")).toHaveText('name,value\n"unfinished');
  await page.getByRole("tab", { name: "export.csv" }).click();
  await expect.poll(position).toEqual(saved);
  await body.getByRole("button", { name: "Source" }).click();
  await expect(body.getByTestId("preview-text")).toHaveText(source);
  await expect.poll(position).toEqual([0, 0]);
  await body.getByRole("button", { name: "Table" }).click();
  await expect(table).toBeVisible();
  await find.press("Escape");
  await expect(body).toHaveCount(0);
  await expect(panel(page).getByTestId("attachment-chip")).toBeFocused();
  await file.getByTestId("attachment-open").click();
  await expect(body.getByTestId("preview-cut")).toBeVisible();
  await page.reload();
  await page.route(sheet, route => route.abort(), { times: 1 });
  await body.getByTestId("preview-show-all").click();
  await expect(body.getByTestId("lazy-retry")).toBeVisible();
  const tab = page.getByRole("tab", { name: "export.csv" });
  await page.route(sheet, async route => {
    await tab.focus();
    await route.continue();
  }, { times: 1 });
  await body.getByTestId("lazy-retry").click();
  await expect(table).toBeVisible();
  await expect(tab).toBeFocused();
  await file.getByTestId("attachment-remove").click();
  await expect(table).toHaveCount(0);
});

test("the preview renders files in tabs, caps large files and reopens from a copied link", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "previews");
  await createTask(state, board, "Read the plans");
  const ref = `${board}#1`;
  const plan = "# Test plan\n\n| Case | Result |\n| :--- | ---: |\n| A1 | **pass** |\n\n```\nboard attach get att_1\n```\n";
  const markdown = await upload(state, { item: ref, name: "plan.md", type: "text/markdown" }, Buffer.from(plan));
  await upload(state, { item: ref, name: "data.json", type: "application/json" }, Buffer.from('{"a":1,"b":[1,2]}'));
  const notes = await upload(state, { item: ref, name: "notes.txt", type: "text/plain" }, Buffer.from("line one\nline two\n"));
  await upload(state, { item: ref, name: "long.log", type: "text/x-log" }, Buffer.from("x".repeat(300 * 1024)));
  await upload(state, { item: ref, name: "empty.txt", type: "text/plain" }, Buffer.alloc(0));
  await upload(state, { item: ref, name: "blob.bin", type: "application/octet-stream" }, Buffer.from([0, 1, 2, 3]));

  await authorize(page, state);
  await page.goto(`${boardUrl(state, board)}/i/1`);
  await expect(panel(page)).toHaveAttribute("data-loaded", "true", { timeout: 15_000 });
  const rows = section(page).locator('[data-testid="attachment"]');
  await expect(rows).toHaveCount(6);
  const dialog = page.locator('[data-testid="attachment-preview"]');
  const title = dialog.getByRole("tab", { selected: true });

  // Markdown: headings, a table with aligned columns, a code block with Copy.
  await rows.nth(0).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("plan.md");
  await expect(title).toBeFocused();
  await expect(dialog.getByRole("tab")).toHaveCount(1);
  const md = dialog.locator('[data-testid="preview-markdown"]');
  await expect(md.locator("th")).toHaveText(["Case", "Result"]);
  await expect(md.locator("td").nth(1)).toHaveAttribute("data-align", "right");
  await expect(md.locator("td strong")).toHaveText("pass");
  await expect(md.locator("pre .md-copy")).toHaveText("Copy");
  // View raw shows the source as text.
  await dialog.locator('[data-testid="preview-raw"]').click();
  await expect(dialog.locator('[data-testid="preview-text"]')).toContainText("| Case | Result |");

  // Each click opens one tab. The attachment list remains on the task.
  await rows.nth(1).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("data.json");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText('{\n  "a": 1,\n  "b": [\n    1,\n    2\n  ]\n}');
  await rows.nth(2).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("notes.txt");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText("line one\nline two\n");
  await expect(dialog.getByRole("tab")).toHaveCount(3);
  await expect(rows).toHaveCount(6);
  await rows.nth(0).locator('[data-testid="attachment-open"]').click();
  await expect(dialog.getByRole("tab")).toHaveCount(3);
  await expect(title).toHaveText("plan.md");
  await title.press("ArrowRight");
  await expect(title).toHaveText("data.json");
  await title.press("Delete");
  await expect(title).toHaveText("notes.txt");
  await expect(title).toBeFocused();
  await expect(dialog.getByRole("tab")).toHaveCount(2);

  // A long file shows its first 256 KB, then all of it on request.
  await rows.nth(3).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("long.log");
  await expect(dialog.locator('[data-testid="preview-cut"]')).toContainText("Showing the first 256 KB of 300 KB");
  const text = dialog.locator('[data-testid="preview-text"]');
  await expect.poll(() => text.evaluate((el) => el.textContent?.length ?? 0)).toBe(256 * 1024);
  await dialog.locator('[data-testid="preview-show-all"]').click();
  await expect.poll(() => text.evaluate((el) => el.textContent?.length ?? 0)).toBe(300 * 1024);
  await expect(dialog.locator('[data-testid="preview-cut"]')).toHaveCount(0);
  // The body is a named tabpanel: Tab reaches it and PageDown scrolls it.
  const body = dialog.locator('[data-testid="preview-body"]');
  await expect(body).toHaveAttribute("role", "tabpanel");
  await expect(body).toHaveAccessibleName("long.log");
  await dialog.locator('[data-testid="preview-close"]').focus();
  await page.keyboard.press("Tab");
  await expect(body).toBeFocused();
  expect(await body.evaluate((el) => el.scrollTop)).toBe(0);
  await page.keyboard.press("PageDown");
  await expect.poll(() => body.evaluate((el) => el.scrollTop)).toBeGreaterThan(0);
  const divider = panel(page).getByRole("separator", { name: "Resize preview" });
  await divider.focus();
  await page.keyboard.press("Shift+Tab");
  await expect.poll(() => panel(page).locator(".item-content :focus").count()).toBe(1);

  // An empty file previews as empty; a binary offers its download; ← steps back.
  await rows.nth(4).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("empty.txt");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText("");
  await rows.nth(5).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("blob.bin");
  await expect(dialog.locator('[data-testid="preview-unavailable"]')).toContainText("no preview for application/octet-stream");
  await expect(dialog.locator('[data-testid="preview-download-fallback"]')).toBeVisible();
  await title.press("ArrowLeft");
  await expect(title).toHaveText("empty.txt");

  // The address names the open file, so a copied link (or a reload) reopens it.
  await expect.poll(() => page.evaluate(() => location.hash)).toMatch(/\/i\/1\/a\/att_[0-9A-Za-z]+$/);
  await page.reload();
  await expect(title).toHaveText("empty.txt", { timeout: 15_000 });
  await expect(dialog.getByRole("tab")).toHaveCount(1);
  // Following another file's address on the same item switches the preview.
  await page.evaluate((id) => (location.hash = location.hash.replace(/\/a\/att_[0-9A-Za-z]+$/, `/a/${id}`)), notes.attachment.id as string);
  await expect(title).toHaveText("notes.txt");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect.poll(() => page.evaluate(() => location.hash)).toMatch(/\/i\/1$/);

  const asker = await newAgent(state, "reader");
  await joinBoard(state, board, asker);
  await rpc(state, "set_waiting", { item: ref, agent: state.agent.name, question: "Ready to ship?" }, asker);
  const waiting = `${state.httpUrl}/#/waiting/b/${board}/i/1`;
  await page.goto(`${waiting}/a/${notes.attachment.id}`);
  await expect(title).toHaveText("notes.txt");
  await section(page).getByRole("button", { name: "plan.md", exact: true }).click();
  await expect(title).toHaveText("plan.md");
  await expect(page).toHaveURL(`${waiting}/a/${markdown.attachment.id}`);
  await title.press("Escape");
  await expect(page).toHaveURL(waiting);

  const saved = `${boardUrl(state, board)}/i/1/a/`;
  let failLookup = true;
  await page.route("**/api/v1/rpc", (route) => {
    const request = route.request().postDataJSON();
    if (request.method === "list_attachments") {
      request.params.limit = 1;
      return route.continue({ postData: JSON.stringify(request) });
    }
    if (failLookup && request.method === "get_attachment" && request.params.attachment === notes.attachment.id) {
      failLookup = false;
      return route.abort();
    }
    return route.fallback();
  });
  await page.goto(saved + notes.attachment.id);
  await expect(dialog).toContainText("Could not load the preview.");
  await expect(page).toHaveURL(saved + notes.attachment.id);
  await dialog.getByRole("button", { name: "Retry" }).click();
  await expect(title).toHaveText("notes.txt");
  await expect(page).toHaveURL(saved + notes.attachment.id);
  const slug = `${board}-renamed`;
  await rpc(state, "update_board", { board, slug });
  await expect(page).toHaveURL(`${boardUrl(state, slug)}/i/1/a/${notes.attachment.id}`);
  await page.goto(saved + markdown.attachment.id);
  await expect(title).toHaveText("plan.md");
  await expect(dialog.getByRole("tab")).toHaveCount(2);
});
