import { readFileSync } from "node:fs";
import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { authorize, boardUrl, createBoard, createTask, joinBoard, newAgent, openFeedGroups, readState, TINY_PNG, upload } from "../helpers";

// File attachments in the item panel (phase 13): upload through the panel,
// list and card count, the preview (an image from a `blob:` URL), a download with
// the bearer header, removal, and another actor's upload arriving live.

const panel = (page: Page) => page.locator('[data-testid="item-panel"]');
const section = (page: Page) => panel(page).locator('[data-testid="attachments-section"]');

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
  const dialog = page.locator('[data-testid="attachment-preview-dialog"]');
  await expect(dialog.locator('[data-testid="preview-title"]')).toHaveText("pixel.png");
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

test("the preview renders markdown, JSON and text, steps with the arrows, caps large files and reopens from a copied link", async ({ page }) => {
  const state = readState();
  const board = await createBoard(state, "previews");
  await createTask(state, board, "Read the plans");
  const ref = `${board}#1`;
  const plan = "# Test plan\n\n| Case | Result |\n| :--- | ---: |\n| A1 | **pass** |\n\n```\nboard attach get att_1\n```\n";
  await upload(state, { item: ref, name: "plan.md", type: "text/markdown" }, Buffer.from(plan));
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
  const dialog = page.locator('[data-testid="attachment-preview-dialog"]');
  const title = dialog.locator('[data-testid="preview-title"]');

  // Markdown: headings, a table with aligned columns, a code block with Copy.
  await rows.nth(0).locator('[data-testid="attachment-open"]').click();
  await expect(title).toHaveText("plan.md");
  const md = dialog.locator('[data-testid="preview-markdown"]');
  await expect(md.locator("th")).toHaveText(["Case", "Result"]);
  await expect(md.locator("td").nth(1)).toHaveAttribute("data-align", "right");
  await expect(md.locator("td strong")).toHaveText("pass");
  await expect(md.locator("pre .md-copy")).toHaveText("Copy");
  // View raw shows the source as text.
  await dialog.locator('[data-testid="preview-raw"]').click();
  await expect(dialog.locator('[data-testid="preview-text"]')).toContainText("| Case | Result |");

  // → steps through the section's files: JSON pretty-printed, text in monospace.
  await page.keyboard.press("ArrowRight");
  await expect(title).toHaveText("data.json");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText('{\n  "a": 1,\n  "b": [\n    1,\n    2\n  ]\n}');
  await page.keyboard.press("ArrowRight");
  await expect(title).toHaveText("notes.txt");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText("line one\nline two\n");

  // A long file shows its first 256 KB, then all of it on request.
  await page.keyboard.press("ArrowRight");
  await expect(title).toHaveText("long.log");
  await expect(dialog.locator('[data-testid="preview-cut"]')).toContainText("Showing the first 256 KB of 300 KB");
  const text = dialog.locator('[data-testid="preview-text"]');
  await expect.poll(() => text.evaluate((el) => el.textContent?.length ?? 0)).toBe(256 * 1024);
  await dialog.locator('[data-testid="preview-show-all"]').click();
  await expect.poll(() => text.evaluate((el) => el.textContent?.length ?? 0)).toBe(300 * 1024);
  await expect(dialog.locator('[data-testid="preview-cut"]')).toHaveCount(0);
  // The body is a named region in the focus trap: Tab reaches it and PageDown scrolls it.
  const body = dialog.locator('[data-testid="preview-body"]');
  await expect(body).toHaveAttribute("role", "region");
  await expect(body).toHaveAttribute("aria-label", "Contents of long.log");
  await dialog.locator('[data-testid="preview-close"]').focus();
  await page.keyboard.press("Tab");
  await expect(body).toBeFocused();
  expect(await body.evaluate((el) => el.scrollTop)).toBe(0);
  await page.keyboard.press("PageDown");
  await expect.poll(() => body.evaluate((el) => el.scrollTop)).toBeGreaterThan(0);
  // Tab from the last stop wraps to the first control, never out of the dialog.
  await page.keyboard.press("Tab");
  await expect(dialog.locator('[data-testid="preview-prev"]')).toBeFocused();

  // An empty file previews as empty; a binary offers its download; ← steps back.
  await page.keyboard.press("ArrowRight");
  await expect(title).toHaveText("empty.txt");
  await expect(dialog.locator('[data-testid="preview-text"]')).toHaveText("");
  await page.keyboard.press("ArrowRight");
  await expect(title).toHaveText("blob.bin");
  await expect(dialog.locator('[data-testid="preview-unavailable"]')).toContainText("no preview for application/octet-stream");
  await expect(dialog.locator('[data-testid="preview-download-fallback"]')).toBeVisible();
  await page.keyboard.press("ArrowLeft");
  await expect(title).toHaveText("empty.txt");

  // The address names the open file, so a copied link (or a reload) reopens it.
  await expect.poll(() => page.evaluate(() => location.hash)).toMatch(/\/i\/1\/a\/att_[0-9A-Za-z]+$/);
  await page.reload();
  await expect(page.locator('[data-testid="attachment-preview-dialog"] [data-testid="preview-title"]')).toHaveText("empty.txt", { timeout: 15_000 });
  // Following another file's address on the same item switches the preview.
  await page.evaluate((id) => (location.hash = location.hash.replace(/\/a\/att_[0-9A-Za-z]+$/, `/a/${id}`)), notes.attachment.id as string);
  await expect(title).toHaveText("notes.txt");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect.poll(() => page.evaluate(() => location.hash)).toMatch(/\/i\/1$/);
});
