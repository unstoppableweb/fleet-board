import { spawn, type ChildProcess } from "node:child_process";
import { closeSync, existsSync, mkdtempSync, openSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import type { FullConfig } from "@playwright/test";
import { adminRpc, agentRpc, E2E_HUMAN, registerAgent, SEED, type Credential } from "./rpc";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

interface DaemonInfo {
  pid: number;
  http_url?: string;
  socket?: string;
}

function resolveBinary(name: "BOARDD_BIN", defaultPath: string): string {
  const path = process.env[name] ? resolve(process.env[name]!) : defaultPath;
  if (!existsSync(path)) {
    throw new Error(`Missing ${name} binary at ${path}. Build it with cargo build -p boardd or set ${name}.`);
  }
  return path;
}

async function waitForDaemon(home: string, daemon: ChildProcess): Promise<DaemonInfo> {
  const path = resolve(home, "run/daemon.json");
  const deadline = Date.now() + 15_000;
  while (Date.now() < deadline) {
    if (existsSync(path)) {
      const info = JSON.parse(readFileSync(path, "utf8")) as DaemonInfo;
      if (info.http_url) return info;
    }
    // The child's own handle, never a raw pid.
    if (daemon.exitCode !== null || daemon.signalCode !== null) {
      throw new Error(`boardd exited before publishing daemon.json; see ${resolve(home, "boardd.log")}.`);
    }
    await delay(100);
  }
  throw new Error(`boardd did not publish run/daemon.json within 15 seconds; see ${resolve(home, "boardd.log")}.`);
}

// Seeded as the human agent, over RPC: one call at a time, so item numbers are fixed.
//   e2e#1 project "Release 1.0" (Active, owned by the builder): e2e#4 and e2e#5 are its tasks
//   e2e#2 project "Docs refresh" (Planned)
//   e2e#3 task, a literal HTML title (Backlog, label "literal")
//   e2e#4 task "Queued UI task" (Queued, owner builder, subscriber reviewer, labels bug + ui)
//   e2e#5 task "Completed example" (Done)
async function seedBaseline(httpUrl: string, socket: string, human: Credential): Promise<void> {
  const call = (method: string, params: Record<string, unknown>) => agentRpc(httpUrl, human.token, method, params);
  await registerAgent(socket, SEED.builder, "agent");
  await registerAgent(socket, SEED.reviewer, "agent");
  const board = SEED.board;
  await call("create_board", { slug: board, name: "E2E board", instructions: SEED.instructions });
  await call("create_label", { board, name: "type", description: "Exclusive: one type per item" });
  await call("create_label", { board, name: "bug", color: SEED.labels.bug, group: "type" });
  await call("create_label", { board, name: "feature", color: SEED.labels.feature, group: "type" });
  await call("create_label", { board, name: "ui", color: SEED.labels.ui, applies_to: "task" });
  await call("create_label", { board, name: "literal" });
  // Seeded items leave their creator unsubscribed (the daemon default is
  // `all`), so each names exactly the subscribers the tests expect.
  await call("create_item", {
    creator_level: "none",
    board, kind: "project", title: "Release 1.0", status: "Active",
    owner: SEED.builder, priority: "high", labels: ["feature"],
  });
  await call("create_item", { creator_level: "none", board, kind: "project", title: "Docs refresh", status: "Planned" });
  await call("create_item", {
    creator_level: "none",
    board, kind: "task", title: "<img src=x onerror=alert(1)> literal",
    status: "Backlog", labels: ["literal"], priority: "medium",
  });
  await call("create_item", {
    creator_level: "none",
    board, kind: "task", title: "Queued UI task", status: "Queued", priority: "high",
    labels: ["bug", "ui"], owner: SEED.builder, subscribers: [SEED.reviewer], project: `${board}#1`,
  });
  await call("create_item", { creator_level: "none", board, kind: "task", title: "Completed example", status: "Done", project: `${board}#1` });
}

/** Whether the spawned child has exited, polled until `timeoutMs`. */
async function childExited(daemon: ChildProcess, timeoutMs: number): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (daemon.exitCode === null && daemon.signalCode === null) {
    if (Date.now() >= deadline) return false;
    await delay(50);
  }
  return true;
}

/**
 * Stops the daemon this setup spawned, through the child's own handle:
 * the shutdown request first, then
 * SIGTERM and SIGKILL through `daemon.kill`, which Node never sends once the
 * child has exited, and never to a raw or reused pid. Playwright runs it as a
 * global teardown; `global-teardown.ts` then asks for a shutdown once more
 * and removes the home, and never signals a pid.
 */
async function stopSpawnedDaemon(daemon: ChildProcess, socket: string): Promise<void> {
  if (daemon.exitCode !== null || daemon.signalCode !== null) return;
  try {
    await adminRpc(socket, "shutdown");
  } catch {
    // Already stopping, or the socket is gone: the handle below decides.
  }
  if (await childExited(daemon, 10_000)) return;
  daemon.kill("SIGTERM");
  if (await childExited(daemon, 5_000)) return;
  daemon.kill("SIGKILL");
  await childExited(daemon, 2_000);
}

export default async function globalSetup(_config: FullConfig): Promise<() => Promise<void>> {
  const boarddBin = resolveBinary("BOARDD_BIN", resolve(repoRoot, "target/debug/boardd"));
  // mkdtemp is used instead of a predictable path so concurrent local runs
  // cannot share state or credentials.
  const tempHome = mkdtempSync(join(tmpdir(), "fleet-board-e2e-"));
  const logPath = resolve(tempHome, "boardd.log");
  const logFd = openSync(logPath, "a", 0o600);
  const daemon = spawn(boarddBin, ["--home", tempHome], {
    cwd: repoRoot,
    detached: true,
    // BOARD_EXIT_WITH_PID: the daemon stops once this Playwright runner exits,
    // even if the run is killed before global teardown.
    env: { ...process.env, BOARD_HOME: tempHome, BOARD_HTTP_ADDR: "127.0.0.1:0", BOARD_EXIT_WITH_PID: String(process.pid) },
    stdio: ["ignore", logFd, logFd],
  });
  closeSync(logFd);
  daemon.unref();

  try {
    if (!daemon.pid) throw new Error("Could not start boardd: the operating system did not return a process id.");
    const info = await waitForDaemon(tempHome, daemon);
    const socket = info.socket ?? resolve(tempHome, "run/boardd.sock");
    // The local administrator (the Unix socket, no token) registers the human
    // agent the UI signs in as. Its token is shown once: it is kept only in
    // the 0600 state file inside this temporary BOARD_HOME, never printed.
    const human = await registerAgent(socket, E2E_HUMAN, "human");
    const state = { home: tempHome, httpUrl: info.http_url!, socket, token: human.token, agent: human.agent, boarddBin };
    writeFileSync(resolve(tempHome, "e2e-state.json"), JSON.stringify(state), { mode: 0o600 });
    process.env.BOARD_HOME = tempHome;
    process.env.BOARD_E2E_HOME = tempHome;
    process.env.BOARDD_BIN = boarddBin;
    await seedBaseline(state.httpUrl, socket, human);
    return () => stopSpawnedDaemon(daemon, socket);
  } catch (error) {
    // Through the child's own handle: Node sends nothing
    // once the child has exited, and never to a raw or reused pid.
    daemon.kill("SIGTERM");
    const deadline = Date.now() + 5_000;
    while (Date.now() < deadline && daemon.exitCode === null && daemon.signalCode === null) {
      await delay(50);
    }
    if (process.env.KEEP_BOARD_HOME !== "1") rmSync(tempHome, { recursive: true, force: true });
    throw error;
  }
}
