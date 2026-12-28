import { defineConfig } from "vitest/config";
import solid from "vite-plugin-solid";

// The daemon serves `dist/` from the binary (crates/board-ui/build.rs) under
// `Content-Security-Policy: default-src 'self'`: no inline scripts, no inline
// `style` attributes in HTML, no `data:` URLs. Hashed names under `assets/`
// are served as immutable.
export default defineConfig({
  plugins: [solid(), {
    name: "per-import-styles",
    apply: "build",
    transform(_code, id) {
      if (id === "\0vite/preload-helper.js") return 'export { preload as __vitePreload } from "/src/lazyStyles.ts";';
    },
  }],
  base: "/",
  build: {
    outDir: "dist",
    emptyOutDir: true,
    assetsDir: "assets",
    assetsInlineLimit: 0,
    modulePreload: {
      polyfill: false,
      resolveDependencies(file, dependencies, { hostId, hostType }) {
        // These panels open only after an action. Their imports still load
        // the JS graph, and the preload helper still waits for all their CSS.
        // Keep the hints for startup, direct routes and the drag path.
        const onDemand = /^assets\/(BoardActivity|CreateItemForm|FindPrMenu|InboxPanel|InstructionsPanel|Members|Palette|SignInHelp|WaitingList)-/;
        return hostType === "js" && hostId.startsWith("assets/index-") && onDemand.test(file)
          ? dependencies.filter((dependency) => dependency.endsWith(".css"))
          : dependencies;
      },
    },
    target: "es2022",
    sourcemap: false,
    // Each lazy panel's stylesheets load with its chunk (`views/panelStyles.ts`),
    // not in the first load: they are several KB gzipped (the entry-trim PR).
    // Vite's preload helper fetches a chunk's CSS with its JS
    // and waits for it, so a panel never renders unstyled; the CSS is a
    // same-origin `<link>`, allowed by `default-src 'self'`.
    cssCodeSplit: true,
    // The module graph, for the per-chunk and task-open budgets
    // (scripts/check-ui-budget.sh). `scripts/build-ui.sh` moves it out of
    // dist once checked, so it is neither embedded nor served.
    manifest: true,
    rolldownOptions: {
      output: {
        // Everything the page loads at start is one entry chunk, and each lazy
        // panel (`views/lazy.tsx`) its own chunk importing from it. Without this
        // group the bundler splits the modules both share (the Solid runtime,
        // the API client) into a third chunk that `index.html` modulepreloads,
        // which costs the first load more than the lazy panels save.
        //
        // The item state is a static dependency of the item panel, so Vite
        // preloads both on the same open. The other shared lazy chunks
        // (Markdown, the menu kit, mentions, the mention field) each have
        // their own importers, so a merge makes some surface
        // load code it doesn't use (measured: merging the panel's helpers
        // added 19 to 36 KB to the inbox, the create form, board settings and
        // the palette). Splitting costs about 25 KB of the total, which the
        // total cap counts and no user loads.
        codeSplitting: {
          groups: [
            { name: "index", tags: ["$initial"] },
            {
              name: "itemState",
              test: /[/\\]store[/\\](?:item|itemController|threads|milestoneNames)\.ts$/,
              includeDependenciesRecursively: false,
            },
          ],
        },
        // Seven-character content hashes keep asset names short. Base 36
        // compresses the filenames in the entry's preload table.
        hashCharacters: "base36",
        entryFileNames: "assets/[name]-[hash:7].js",
        chunkFileNames: "assets/[name]-[hash:7].js",
        assetFileNames: "assets/[name]-[hash:7][extname]",
      },
    },
  },
  server: { open: false },
  preview: { open: false },
  test: {
    environment: "node",
    include: ["src/**/*.test.ts"],
    // At most four test workers: an unbounded run on a many-core Mac starves
    // memory (owner rule after the 2026-11-12 WindowServer crash: six or fewer).
    maxWorkers: 4,
  },
});
