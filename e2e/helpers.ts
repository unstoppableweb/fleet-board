import { readFileSync } from "node:fs";
import { randomUUID } from "node:crypto";
import type { Locator, Page } from "@playwright/test";
import { expect } from "@playwright/test";
import { adminRpc, agentRpc, agentUpload, registerAgent, type AgentRef, type Credential } from "./rpc";

export interface E2EState {
  home: string;
  httpUrl: string;
  /** The daemon's Unix socket: the local administrator, without a token. */
  socket: string;
  /** The human agent's token (global setup registered it). */
  token: string;
  agent: AgentRef;
  boarddBin: string;
}

export function readState(): E2EState {
  const home = process.env.BOARD_E2E_HOME;
  if (!home) throw new Error("Playwright global setup did not set BOARD_E2E_HOME.");
  return JSON.parse(readFileSync(`${home}/e2e-state.json`, "utf8")) as E2EState;
}

export function uniqueSlug(prefix: string): string {
  return `${prefix}-${randomUUID().replaceAll("-", "").slice(0, 10)}`;
}

// No token ever appears in test output (AGENTS.md): never in a URL Playwright
// navigates to, an assertion value, or a request Playwright logs. Seeding
// uses Node's fetch and http, whose errors carry no headers.

/** Calls `method` as the human agent, or as `as` (another registered agent). */
export async function rpc(state: E2EState, method: string, params: Record<string, unknown>, as?: Credential): Promise<any> {
  return agentRpc(state.httpUrl, as?.token ?? state.token, method, params);
}

/** Uploads a file to `item` as the human agent, or as `as`. */
export async function upload(state: E2EState, meta: { item: string; name: string; type?: string; comment?: string }, bytes: Uint8Array, as?: Credential): Promise<any> {
  return agentUpload(state.httpUrl, as?.token ?? state.token, meta, bytes);
}

/** A 1×1 PNG (a real signature, so the daemon's sniffer keeps `image/png`). */
export const TINY_PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==", "base64");

/** Calls `method` as the local administrator over the Unix socket. */
export async function admin(state: E2EState, method: string, params: Record<string, unknown> = {}): Promise<any> {
  return adminRpc(state.socket, method, params);
}

/** Registers a fresh agent with a unique name (its token stays in memory). */
export async function newAgent(
  state: E2EState,
  prefix: string,
  kind: "human" | "agent" = "agent",
  displayName?: string,
): Promise<Credential> {
  return registerAgent(state.socket, uniqueSlug(prefix), kind, displayName);
}

/** Creates a board as the human agent (its creator, so a member). */
export async function createBoard(
  state: E2EState,
  prefix: string,
  options: { name?: string; instructions?: string } = {},
): Promise<string> {
  const slug = uniqueSlug(prefix);
  await rpc(state, "create_board", { slug, name: options.name ?? `E2E ${prefix}`, ...(options.instructions ? { instructions: options.instructions } : {}) });
  return slug;
}

export interface ItemOptions {
  status?: string;
  /** How the creator is subscribed (`none`: not at all); the daemon default is `all`. */
  creator_level?: "all" | "status" | "none";
  owner?: string;
  subscribers?: string[];
  priority?: string;
  labels?: string[];
  create_missing?: boolean;
  parent?: string;
  project?: string;
  /** Pull-request references, either form (`owner/repo#123` or a GitHub PR URL). */
  pull_requests?: string[];
}

/** Creates a task (as the human agent, or `as`); the result is `{ item, … }`. */
export async function createTask(state: E2EState, board: string, title: string, options: ItemOptions = {}, as?: Credential): Promise<any> {
  return rpc(state, "create_item", { board, kind: "task", title, ...options }, as);
}

/** Creates a project item on `board`. */
export async function createProjectItem(state: E2EState, board: string, title: string, options: ItemOptions = {}, as?: Credential): Promise<any> {
  return rpc(state, "create_item", { board, kind: "project", title, ...options }, as);
}

/** Moves `item` (a `slug#n` reference) to the column named `status`. */
export async function moveItem(state: E2EState, item: string, status: string, as?: Credential): Promise<any> {
  return rpc(state, "move_item", { item, to: { status } }, as);
}

export async function getItem(state: E2EState, item: string): Promise<any> {
  return rpc(state, "get_item", { item });
}

/** Joins `board` as `as`: agents must be members to change a board. */
export async function joinBoard(state: E2EState, board: string, as: Credential): Promise<void> {
  await rpc(state, "join_board", { board }, as);
}

/**
 * Gives the page's context the token the way the UI keeps it (localStorage),
 * through an init script, so no navigated URL carries it.
 */
export async function authorize(page: Page, state: E2EState, as?: Credential): Promise<void> {
  await page.context().addInitScript((token: string) => {
    try {
      if (!localStorage.getItem("board.token")) localStorage.setItem("board.token", token);
    } catch {
      // Storage unavailable: the page shows the unauthorized view.
    }
  }, as?.token ?? state.token);
}

/** The address of a board's task view, or its project view. */
export function boardUrl(state: E2EState, board: string, kind: "task" | "project" = "task"): string {
  return `${state.httpUrl}/#/b/${encodeURIComponent(board)}${kind === "project" ? "/projects" : ""}`;
}

export async function openBoard(page: Page, state: E2EState, board: string, as?: Credential, kind: "task" | "project" = "task"): Promise<void> {
  await authorize(page, state, as);
  await page.goto(boardUrl(state, board, kind));
  await expect(page.locator('main.board[data-loaded="true"]')).toBeVisible({ timeout: 15_000 });
  await expect(page.locator('[data-testid="connection"]')).toHaveAttribute("data-state", "live", { timeout: 10_000 });
}

export function column(page: Page, name: string) {
  return page.locator(`section.column[data-status-name="${name}"]`);
}

export async function blockLiveUpdates(page: Page): Promise<void> {
  await page.route(/\/api\/v1\/(?:inbox\/)?events(?:\?|$)/, (route) => route.abort());
  await page.route("**/api/v1/rpc", (route) => {
    const method = route.request().postDataJSON()?.method;
    return method === "events_after" || method === "inbox_after" ? route.abort() : route.continue();
  });
}

/** Holds the board event stream requests and blocks the short reads until end(). */
export async function holdBoardStream(page: Page): Promise<{ end: () => void }> {
  let ended = false;
  let answered = false;
  let release: () => void = () => undefined;
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route(
    (url) => url.pathname === "/api/v1/events",
    async (route) => {
      if (answered) return route.fallback();
      await held;
      // The next stream request gets the reset.
      if (route.request().failure() !== null) return;
      try {
        await route.fulfill({ status: 410, contentType: "application/json", body: JSON.stringify({ ok: false, error: { code: "snapshot_required", message: "cursor expired", retryable: true } }) });
        answered = true;
      } catch {
        // The next stream request gets the reset.
      }
    },
  );
  await page.route("**/api/v1/rpc", (route) => {
    if (ended) return route.fallback();
    const method = route.request().postDataJSON()?.method;
    return method === "events_after" || method === "inbox_after" ? route.abort() : route.fallback();
  });
  return {
    end: () => {
      ended = true;
      release();
    },
  };
}

export async function waitForDrag(source: Locator): Promise<void> {
  await expect(source.locator('xpath=ancestor::*[@data-dnd-ready="true"][1]')).toBeVisible();
}

export async function dragCard(page: Page, reference: string, targetName: string): Promise<void> {
  const card = page.locator(`article.card[data-ref="${reference}"]`);
  await waitForDrag(card);
  const targetScroll = column(page, targetName).locator("[data-scroll]");
  await card.scrollIntoViewIfNeeded();
  await targetScroll.scrollIntoViewIfNeeded();
  const source = await card.boundingBox();
  const target = await targetScroll.boundingBox();
  if (!source || !target) throw new Error("Could not measure the source card or target column for drag-and-drop.");
  const startX = source.x + source.width / 2;
  const startY = source.y + source.height / 2;
  const dropX = target.x + target.width / 2;
  const dropY = target.y + Math.min(target.height / 2, 180);
  await page.mouse.move(startX, startY);
  await page.mouse.down();
  await page.mouse.move(startX + 10, startY + 8, { steps: 3 });
  await page.mouse.move(dropX, dropY, { steps: 12 });
  await page.mouse.up();
}

/**
 * Opens every closed group of the item feed (the collapsed activity), so
 * its events show as rows. A group stays open (by its key) as live events
 * join it; a group that forms later needs another call.
 */
export async function openFeedGroups(page: Page): Promise<void> {
  const feed = page.locator('[data-testid="feed"]').first();
  await expect(feed).toBeVisible();
  // Comments can render before `item_history` arrives; wait for a history row or group.
  await expect(feed.locator('[data-testid="history-entry"], [data-testid="feed-group"]').first()).toBeVisible();
  const closed = feed.locator('[data-testid="feed-group-toggle"][aria-expanded="false"]');
  for (let tries = 0; tries < 50 && (await closed.count()) > 0; tries += 1) await closed.first().click();
}

// The token gate's inputs (G1 to G5), built at run time from neutral steps (test-only).
export { gate2Form, gateForm, gateTitle, seededBody } from "../crates/board-ui/web/src/testForms";

/** The project page's test data: what `seedProject` makes. */
export const PROJECT_TASKS: ReadonlyArray<[status: string, count: number]> = [["Backlog", 6], ["Todo", 5], ["In Progress", 4], ["In Review", 2], ["Done", 7]];

const PROJECT_TITLES = [
  "Draft the store listing", "Plan the beta cohort", "Collect crash reports", "Write the release checklist", "Audit app permissions", "Prepare marketing screenshots",
  "Update the onboarding flow", "Fix the login timeout", "Add offline mode banner", "Localize the settings screen", "Review push notification copy",
  "Ship the new tab bar", "Migrate to the new API client", "Tune image caching", "Polish the dark theme",
  "Review the payment sheet", "Review the accessibility pass",
  "Set up the release branch", "Upgrade the build tools", "Fix the crash on launch", "Add analytics events", "Design the app icon", "Write the privacy notes", "Run the smoke tests",
];

/**
 * A project for the project page: "Mobile release", due in three weeks, its
 * lead the first owner, and 24 tasks over Backlog 6, Todo 5 (the board's
 * Queued, renamed), In Progress 4, In Review 2 and Done 7 (moved there from
 * In Review). Every eighth task has no owner (3); the others go round
 * `owners` (7 each for three). A few labels, and 3 comments.
 */
export async function seedProject(state: E2EState, board: string, owners: Credential[]): Promise<{ project: any; tasks: any[] }> {
  for (const owner of owners) await joinBoard(state, board, owner);
  const info = await rpc(state, "get_board", { board });
  const queued = (info.task_statuses as Array<{ id: string; name: string }>).find((status) => status.name === "Queued");
  if (queued) await rpc(state, "update_status", { board, kind: "task", status: queued.id, name: "Todo" });
  const at = new Date(Date.now() + 21 * 86_400_000);
  const due = `${at.getFullYear()}-${String(at.getMonth() + 1).padStart(2, "0")}-${String(at.getDate()).padStart(2, "0")}`;
  const project = await rpc(state, "create_item", { board, kind: "project", title: "Mobile release", due, owner: owners[0]?.agent.name, description: "Ship the 2.0 mobile app to both stores." });
  const ref = `${board}#${project.item.number}`;
  const labels = [["ios"], ["android"], ["design"], [], ["ios", "design"]];
  const tasks: any[] = [];
  let n = 0;
  for (const [status, count] of PROJECT_TASKS) {
    for (let i = 0; i < count; i += 1, n += 1) {
      const owner = n % 8 === 7 ? undefined : owners[n % owners.length];
      const task = await createTask(state, board, PROJECT_TITLES[n] ?? `Task ${n + 1}`, {
        status: status === "Done" ? "In Review" : status,
        project: ref,
        labels: labels[n % labels.length],
        create_missing: true,
        ...(owner ? { owner: owner.agent.name } : {}),
      });
      if (status === "Done") await moveItem(state, `${board}#${task.item.number}`, "Done");
      tasks.push(task);
    }
  }
  await rpc(state, "add_comment", { item: ref, body: "The release branch is cut; testing starts Monday." }, owners[0]);
  await rpc(state, "add_comment", { item: `${board}#${tasks[0].item.number}`, body: "Waiting on the store review guidelines." }, owners[1]);
  await rpc(state, "add_comment", { item: ref, body: "The beta date moves by two days." }, owners[2]);
  return { project, tasks };
}

/** Two animation frames have drawn: what a click or a key press started in the page has run. */
export async function frames(page: Page): Promise<void> {
  await page.evaluate(() => new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
}

/** Open an action from the item header. Menu rows are portaled outside the panel. */
export async function pickItemAction(page: Page, action: string): Promise<void> {
  await page.getByTestId("item-actions").click();
  await page.getByTestId("item-actions-menu").getByTestId(action).click();
}
