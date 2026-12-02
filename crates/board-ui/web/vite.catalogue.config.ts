import { defineConfig } from "vite";
import solid from "vite-plugin-solid";

// The primitives' catalogue (`src/ui/catalogue/`): a page of every primitive
// in its variants and states, for headless screenshots (scripts/ui-screenshots.sh)
// in place of Storybook. Built on its own into `dist-catalogue/`: it never
// ships in `dist/`, so it costs the app's bundle nothing.
export default defineConfig({
  plugins: [solid()],
  base: "./",
  build: {
    outDir: "dist-catalogue",
    emptyOutDir: true,
    target: "es2022",
    sourcemap: false,
    rolldownOptions: { input: "catalogue.html" },
  },
});
