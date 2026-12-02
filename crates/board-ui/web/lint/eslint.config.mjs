// Design lint for the web UI's TSX (docs/design/lint.md): no design values
// in inline styles, Solid's style prop in its object form, and no
// innerHTML. Today's exceptions are counted in
// crates/board-ui/web/lint/baseline.json and may only go down.
import solid from "eslint-plugin-solid";
import tseslint from "typescript-eslint";
import fleetDesign from "./plugins/eslint-fleet.mjs";

export default [
  {
    files: ["src/**/*.{ts,tsx}"],
    ignores: ["src/**/*.test.ts", "src/**/*.scratch.test.ts"],
    languageOptions: {
      parser: tseslint.parser,
      parserOptions: { ecmaFeatures: { jsx: true }, sourceType: "module" },
    },
    // No comment can turn a rule off or reconfigure it (`eslint-disable…`,
    // `/* eslint rule: "off" */`): a problem is always counted. An agreed
    // exception goes in disable-allowlist.json and the baseline instead.
    linterOptions: { noInlineConfig: true, reportUnusedDisableDirectives: "off" },
    plugins: { solid, "fleet-design": fleetDesign },
    rules: {
      "fleet-design/no-inline-style-design": "error",
      "solid/style-prop": "error",
      "solid/no-innerhtml": "error",
    },
  },
];
