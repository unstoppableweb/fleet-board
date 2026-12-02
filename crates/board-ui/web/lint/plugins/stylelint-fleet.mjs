// fleet/token-vars: every `var(--name)` names a token declared in
// `src/styles/tokens.css`, or a custom property the same file declares on
// a component selector (a local property, such as a card's `--accent`).
// Names declared only under `:root` elsewhere (the legacy layer,
// `legacy.css`) are reported, so the ratchet counts every use of the
// legacy layer until P2 moves each surface onto the roles
// (docs/design/lint.md).
import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import valueParser from "postcss-value-parser";
import stylelint from "stylelint";

const {
  createPlugin,
  utils: { report, ruleMessages },
} = stylelint;

const ruleName = "fleet/token-vars";
const messages = ruleMessages(ruleName, {
  rejected: (name) => `Unknown or legacy custom property "${name}": use a role or scale token from tokens.css (docs/design/colors.md)`,
});

const TOKENS = resolve(dirname(fileURLToPath(import.meta.url)), "../../src/styles/tokens.css");

let tokenNames;
function tokens() {
  if (tokenNames === undefined) {
    tokenNames = new Set();
    for (const match of readFileSync(TOKENS, "utf8").matchAll(/(--[\w-]+)\s*:/g)) tokenNames.add(match[1]);
  }
  return tokenNames;
}

function isRootRule(node) {
  for (let parent = node.parent; parent; parent = parent.parent) {
    if (parent.type === "rule") return parent.selectors.every((selector) => selector.trim().startsWith(":root"));
  }
  return false;
}

/** @type {import("stylelint").Rule} */
const rule = (enabled) => (root, result) => {
  if (!enabled) return;
  const known = tokens();
  const local = new Set();
  root.walkDecls((decl) => {
    if (decl.prop.startsWith("--") && !isRootRule(decl)) local.add(decl.prop);
  });
  root.walkDecls((decl) => {
    if (!decl.value.includes("var(")) return;
    valueParser(decl.value).walk((node) => {
      if (node.type !== "function" || node.value !== "var") return;
      const name = node.nodes[0]?.value;
      if (name === undefined || known.has(name) || local.has(name)) return;
      report({ ruleName, result, node: decl, word: name, message: messages.rejected(name) });
    });
  });
};
rule.ruleName = ruleName;
rule.messages = messages;

export default createPlugin(ruleName, rule);
