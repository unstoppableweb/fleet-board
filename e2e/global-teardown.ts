import { existsSync, realpathSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import type { FullConfig } from "@playwright/test";
import { adminRpc } from "./rpc";

/** Whether the daemon's own clean shutdown removed its record, polled until `timeoutMs`. */
async function recordRemoved(discoveryPath: string, timeoutMs: number): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (existsSync(discoveryPath)) {
    if (Date.now() >= deadline) return false;
    await delay(50);
  }
  return true;
}

// Teardown only ever touches the temporary home global setup created. It
// never falls back to the caller's BOARD_HOME: Playwright runs teardown even
// when setup failed early, and a fallback would stop the user's daemon and
// delete their real board.
function ownedHome(): string | undefined {
  const home = process.env.BOARD_E2E_HOME;
  if (!home) return undefined;
  const real = realpathSync(home);
  const tmp = realpathSync(tmpdir());
  const owned = dirname(real) === tmp && basename(real).startsWith("fleet-board-e2e-");
  return owned ? real : undefined;
}

export default async function globalTeardown(_config: FullConfig): Promise<void> {
  if (!process.env.BOARD_E2E_HOME || !existsSync(process.env.BOARD_E2E_HOME)) return;
  const home = ownedHome();
  if (!home) {
    console.warn(`e2e teardown: refusing to touch ${process.env.BOARD_E2E_HOME}, not a fleet-board-e2e temp dir`);
    return;
  }
  const discoveryPath = resolve(home, "run/daemon.json");
  if (existsSync(discoveryPath)) {
    try {
      // The local administrator's shutdown, over this home's own socket.
      await adminRpc(resolve(home, "run/boardd.sock"), "shutdown");
    } catch {
      // Already stopping or stopped: the record below decides.
    }
    // Nothing here signals or probes a pid from a file.
    // Global setup's returned teardown stops the daemon it spawned through
    // its own child handle, and the daemon exits by itself once this runner
    // is gone (BOARD_EXIT_WITH_PID). A record left behind keeps the home.
    if (!(await recordRemoved(discoveryPath, 10_000))) {
      throw new Error(`boardd did not stop cleanly; keeping temporary BOARD_HOME at ${home}`);
    }
  }
  if (process.env.KEEP_BOARD_HOME === "1") {
    console.log(`Keeping temporary BOARD_HOME at ${home}`);
  } else {
    rmSync(home, { recursive: true, force: true });
  }
}
