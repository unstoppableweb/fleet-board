// The UI kit's contracts (crates/board-ui/web/src/ui, docs/design/primitives.md) that a
// surface can't see break: an async source never lets the keyboard pick a stale row (a race
// guard), focus comes back to the trigger after a dialog opened from a menu row, and a
// ConfirmDialog inside a popover is part of it. They run on the primitives' catalogue,
// which scripts/build-ui.sh builds into dist-catalogue/ (never shipped).
import { type Page } from "@playwright/test";
import { test, expect } from "../backstop";
import { frames } from "../helpers";
import { existsSync, readFileSync } from "node:fs";
import { extname, join } from "node:path";

const dist = join(process.cwd(), "../crates/board-ui/web/dist-catalogue");
const types: Record<string, string> = { ".html": "text/html", ".js": "text/javascript", ".css": "text/css" };

async function openCatalogue(page: Page): Promise<void> {
  if (!existsSync(join(dist, "catalogue.html"))) throw new Error(`Build the catalogue first (scripts/build-ui.sh): ${dist}`);
  await page.route("http://catalogue.test/**", (route) => {
    const path = join(dist, new URL(route.request().url()).pathname);
    return existsSync(path) ? route.fulfill({ body: readFileSync(path), contentType: types[extname(path)] ?? "application/octet-stream" }) : route.fulfill({ status: 404 });
  });
  await page.goto("http://catalogue.test/catalogue.html");
  await expect(page.getByTestId("catalogue")).toBeVisible();
}

test("an async source never lets Enter pick a stale row, and never says No matches before it answers", async ({ page }) => {
  await openCatalogue(page);
  // Every list state an open picker shows, from its first render on (the catalogue's
  // always-open demo lists are not in a popover).
  await page.evaluate(() => {
    const seen: string[] = [];
    (window as unknown as { seen: string[] }).seen = seen;
    new MutationObserver(() => {
      for (const el of document.querySelectorAll(".ui-popover .ui-menu-state")) seen.push(el.textContent ?? "");
    }).observe(document.body, { subtree: true, childList: true, characterData: true });
  });
  const field = page.getByTestId("cat-combobox-pick");
  const picked = page.getByTestId("cat-picked");

  // Listbox mode: the rows for "" are on screen; "inf" then Enter at once (inside the pause
  // and the round trip) waits for the answer to "inf", then picks its first match.
  await field.focus();
  await expect(page.getByRole("option", { name: "bug" })).toBeVisible();
  await page.keyboard.type("inf");
  await page.keyboard.press("Enter");
  await expect(picked).toHaveText("infra");
  await expect(field).toHaveAttribute("aria-expanded", "false");

  // Typed text no row matches: Enter picks "Create", not the stale first row.
  await field.fill("");
  await expect(page.getByRole("option", { name: "bug" })).toBeVisible();
  await page.keyboard.type("newlabel");
  await page.keyboard.press("Enter");
  await expect(picked).toHaveText("create:newlabel");

  // Menu mode (type-to-filter on an async source): the same rule.
  await page.getByTestId("cat-async-menu-trigger").focus();
  await page.keyboard.press("Enter");
  const menu = page.getByTestId("cat-async-menu");
  await expect(menu.getByRole("menuitemcheckbox", { name: "bug" })).toBeFocused();
  await page.keyboard.type("inf");
  await page.keyboard.press("Enter");
  await expect(picked).toHaveText("menu:infra");

  const seen = await page.evaluate(() => (window as unknown as { seen: string[] }).seen);
  expect(seen).toContain("Loading…");
  expect(seen).not.toContain("No matches");
});

test("a waiting pick: typed before the first answer, dropped by a failed ask or by new text", async ({ page }) => {
  await openCatalogue(page);
  const picked = page.getByTestId("cat-picked");

  // Typed and Enter before the list's first answer: "Create" waits too, and the answer's
  // match wins (the user typed an existing label).
  await page.getByTestId("cat-combobox-pick").focus();
  await page.keyboard.type("inf");
  await page.keyboard.press("Enter");
  await expect(picked).toHaveText("infra");

  // One edit back to the text the rows already answer ("ab" then cleared) drops the pick:
  // the rows for "" never take a pick pressed on "ab".
  const pickField = page.getByTestId("cat-combobox-pick");
  await pickField.fill("");
  // A fresh list: its rows appear with the answer to "".
  await expect(page.getByRole("option", { name: "bug" })).toBeVisible();
  await page.keyboard.type("ab");
  await page.keyboard.press("Enter");
  await page.keyboard.press("ControlOrMeta+a");
  await page.keyboard.press("Backspace");
  // The list asks again for the cleared text and is busy until the answer is on the page:
  // the dropped pick must not take that answer, so the check waits for it.
  const popoverBusy = page.locator('.ui-popover [aria-busy="true"]');
  await expect(popoverBusy).toHaveCount(1);
  await expect(popoverBusy).toHaveCount(0);
  await frames(page);
  await expect(picked).toHaveText("infra");
  await expect(pickField).toHaveAttribute("aria-expanded", "true");
  await page.keyboard.press("Escape");

  // A pick waiting on an ask that fails is dropped: Retry's answer never picks on its own.
  const retryField = page.getByTestId("cat-combobox-retry");
  await retryField.focus();
  await expect(page.getByRole("option", { name: "bug" })).toBeVisible();
  await page.keyboard.type("inf");
  await page.keyboard.press("Enter");
  // The list's own Retry (the catalogue's error demo has one too, outside any popover).
  const retry = page.locator('.ui-popover [data-testid="menu-retry"]');
  await expect(retry).toBeVisible();
  await retry.click();
  // Retry's answer for "inf" (the stale rows for "" held infra too).
  await expect(page.getByRole("option", { name: "bug" })).toHaveCount(0);
  await expect(page.getByRole("option", { name: "infra" })).toBeVisible();
  // The answer is on the page: a pick it made would follow in the same turn.
  await frames(page);
  await expect(picked).toHaveText("infra");
  await expect(retryField).toHaveAttribute("aria-expanded", "true");
  await page.keyboard.press("Escape");

  // New text drops it: in a menu, Esc clears the filter, and the answer to "" picks nothing.
  await page.getByTestId("cat-async-menu-trigger").focus();
  await page.keyboard.press("Enter");
  const menu = page.getByTestId("cat-async-menu");
  await expect(menu.getByRole("menuitemcheckbox", { name: "bug" })).toBeFocused();
  await page.keyboard.type("inf");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Escape");
  await expect(menu.getByRole("menuitemcheckbox", { name: "docs" })).toBeVisible();
  await expect(menu.locator('[role="menu"]')).not.toHaveAttribute("aria-busy", "true");
  await frames(page);
  await expect(picked).toHaveText("infra");
});

test("a dialog opened from a menu row gives focus back to the menu's trigger", async ({ page }) => {
  await openCatalogue(page);
  const trigger = page.getByTestId("cat-actions-trigger");
  const menu = page.getByTestId("cat-actions-menu");

  // A ConfirmDialog: the row that opened it has left with its menu.
  await trigger.focus();
  await page.keyboard.press("Enter");
  await menu.getByTestId("cat-actions-delete").click();
  const confirm = page.getByTestId("cat-confirm");
  await expect(confirm).toBeVisible();
  await expect(confirm.getByRole("button", { name: "Cancel" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(confirm).toBeHidden();
  await expect(trigger).toBeFocused();

  // A dialog popover, picked from the keyboard.
  await page.keyboard.press("Enter");
  await menu.getByTestId("cat-actions-details").focus();
  await page.keyboard.press("Enter");
  const details = page.getByTestId("cat-details");
  await expect(details).toBeVisible();
  await expect.poll(() => details.evaluate((el) => el.contains(document.activeElement))).toBe(true);
  await page.keyboard.press("Escape");
  await expect(details).toBeHidden();
  await expect(trigger).toBeFocused();
});

test("a ConfirmDialog inside a popover is part of it: pressing it never closes the popover", async ({ page }) => {
  await openCatalogue(page);
  await page.getByTestId("cat-details-open").click();
  const details = page.getByTestId("cat-details");
  const dialog = page.getByTestId("cat-remove-confirm");
  await expect(details).toBeVisible();

  // Cancel, by a press.
  await page.getByTestId("cat-details-remove").click();
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Cancel" }).click();
  await expect(dialog).toBeHidden();
  await expect(details).toBeVisible();
  await expect(page.getByTestId("cat-details-remove")).toBeFocused();

  // Esc closes the dialog only.
  await page.getByTestId("cat-details-remove").click();
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(details).toBeVisible();

  // The action, by a press: it runs, and the popover stays.
  await page.getByTestId("cat-details-remove").click();
  await dialog.getByRole("button", { name: "Remove" }).click();
  await expect(page.getByTestId("cat-removed")).toHaveText("1");
  await expect(dialog).toBeHidden();
  await expect(details).toBeVisible();
});
