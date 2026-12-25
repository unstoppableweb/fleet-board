// Design lint for the web UI's CSS (docs/design/lint.md). Colors, shadows,
// layers, radii, spacing and type come from tokens.css; today's exceptions
// are counted in crates/board-ui/web/lint/baseline.json and may only go down.
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import fleet from "./plugins/stylelint-fleet.mjs";

const styles = resolve(dirname(fileURLToPath(import.meta.url)), "../src/styles");

const space = "(?:0|auto|var\\(--space-[a-z]+\\))";
const radius = "(?:0|50%|var\\(--radius-[a-z0-9]+\\))";
const shadow = "var\\(--(?:shadow|effect)-[a-z0-9-]+\\)";
const upTo4 = (step) => new RegExp(`^${step}(?:\\s+${step}){0,3}$`);

export default {
  plugins: [fleet],
  rules: {
    // Color: roles only (colors.md).
    "color-no-hex": true,
    "color-named": "never",
    "function-disallowed-list": ["rgb", "rgba", "hsl", "hsla", "hwb", "lab", "lch", "oklab", "oklch", "color", "color-mix"],
    "fleet/token-vars": true,
    "declaration-property-value-allowed-list": {
      // Layers (overlays.md).
      "z-index": [/^var\(--z-index-[a-z]+\)$/, /^(?:auto|0)$/],
      // Elevation (layout.md): never a hand-written box-shadow.
      "box-shadow": [new RegExp(`^${shadow}(?:\\s*,\\s*${shadow})*$`), /^none$/],
      // Radius (layout.md).
      "/^border(?:-(?:top|bottom|start|end)-(?:left|right|start|end))?-radius$/": [upTo4(radius)],
      // Spacing roles (layout.md).
      "/^(?:margin|padding)(?:-(?:top|right|bottom|left|block|inline)(?:-(?:start|end))?)?$/": [upTo4(space)],
      "/^(?:gap|row-gap|column-gap)$/": [upTo4(space)],
      // Type (typography.md).
      "font-size": [/^var\(--text-[a-z0-9]+\)$/, /^inherit$/],
      "font-weight": [/^var\(--font-weight-[a-z]+\)$/, /^inherit$/],
      "font-family": [/^var\(--font-(?:sans|mono)\)$/, /^inherit$/],
      // Line height from the type scale; `1` only to center a glyph.
      "line-height": [/^var\(--text-[a-z0-9]+--line-height\)$/, /^(?:inherit|normal|1)$/],
      // The shorthand too: `[weight] size[/line-height] family`, all tokens.
      font: [
        /^inherit$/,
        /^(?:var\(--font-weight-[a-z]+\)\s+)?var\(--text-[a-z0-9]+\)(?:\s*\/\s*var\(--text-[a-z0-9]+--line-height\))?\s+var\(--font-(?:sans|mono)\)$/,
      ],
    },
    // Motion (motion.md): name the property that moves.
    "declaration-property-value-disallowed-list": {
      "/^transition(?:-property)?$/": [/\ball\b/],
    },
  },
  overrides: [
    {
      // Where tokens are defined: the roles and scales, and the legacy layer.
      files: [resolve(styles, "tokens.css"), resolve(styles, "catalogue-tokens.css"), resolve(styles, "legacy.css")],
      rules: {
        "color-no-hex": null,
        "color-named": null,
        "function-disallowed-list": null,
        "fleet/token-vars": null,
        "declaration-property-value-allowed-list": null,
      },
    },
  ],
};
