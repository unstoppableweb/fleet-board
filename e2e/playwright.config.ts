import { defineConfig, devices } from "@playwright/test";

const screenshots = Boolean(process.env.UI_SHOTS_DIR);

export default defineConfig({
  testDir: ".",
  testMatch: screenshots ? "screenshots/shots.spec.ts" : "tests/**/*.spec.ts",
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  reporter: [["list"]],
  outputDir: "./test-results",
  globalSetup: "./global-setup.ts",
  globalTeardown: "./global-teardown.ts",
  use: {
    ...devices["Desktop Chrome"],
    headless: true,
    viewport: { width: 1920, height: 1080 },
    // Traces record request headers, including the bearer token: keep them off
    // so no test artifact carries it (AGENTS.md). Failure screenshots show none.
    trace: "off",
    screenshot: "only-on-failure",
  },
});
