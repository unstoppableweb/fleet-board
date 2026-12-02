#!/usr/bin/env node
// Splits the single stylesheet `src/styles.css` into per-surface files under
// `src/styles/`, and rewrites `src/styles.css` as an index of `@import`s in
// the original order, so the cascade is unchanged (DESIGN.md,
// docs/design/lint.md, "Splitting the stylesheet").
//
//   node scripts/split-styles.mjs       (run from crates/board-ui/web)
//
// The cuts are the section comments, `/* ---- Name ---- */`: each section
// becomes one file, named by SURFACES below or by its title. Before the
// first section, the `:root` variables and their dark-mode block become the
// legacy layer (`legacy.css`) and the rest the base rules (`base.css`).
// The pieces joined in order are byte for byte the stylesheet that was
// split, which the script checks before it writes anything.
//
// Re-runnable: a branch that still edits the single stylesheet merges main
// from before the split, then runs this again on its own `styles.css`. A
// new section gets a file named from its title; add it to SURFACES for a
// better name. Afterwards, `node lint/ratchet.mjs --init` re-counts the
// design-lint baseline per file.
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const WEB = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const INDEX = resolve(WEB, "src/styles.css");
const DIR = resolve(WEB, "src/styles");
const TOKENS_IMPORT = '@import "./styles/tokens.css";\n';

/** Section title (up to its first parenthesis) to file name. */
const SURFACES = {
  "Top bar": "shell",
  Notices: "notices",
  "Gate and picker": "picker",
  Board: "board",
  Cards: "card",
  "Toolbar, filters, join prompt, instructions": "toolbar",
  Inbox: "inbox",
  Markdown: "markdown",
  "Item detail panel": "item-panel",
  "Activity feed": "activity",
  Attachments: "attachments",
  "Instructions editor, settings, drop message": "settings",
  "Pull-request references": "pull-requests",
  Presence: "presence",
  Mentions: "mentions",
  "Task relations": "relations",
  "The rich comment input": "rich-input",
  "Board settings": "board-settings",
};
const RESERVED = new Set(["tokens", "legacy", "base"]);

/** Headers for the two files the preamble becomes (sections keep their own comment). */
const HEADERS = {
  legacy:
    "/* The legacy layer: today's variables and values, kept so the UI looks the\n" +
    "   same until each surface moves onto the roles in tokens.css (the P2\n" +
    "   restyle). Every use is counted by the design lint (docs/design/lint.md);\n" +
    "   delete a variable when its last use is gone. */\n\n",
  base: "/* Base rules: the page, links, code, and small helpers. */\n\n",
};

const SECTION = /^\/\* ---- (.+?) -+ ?\*\/$/gm;

function fileFor(title) {
  const key = title.replace(/\s*\(.*$/, "").trim();
  const name = SURFACES[key] ?? key.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
  if (RESERVED.has(name)) throw new Error(`section "${title}" would overwrite ${name}.css: add it to SURFACES`);
  return name;
}

/** The index just past the block whose `{` is at or after `from`. */
function blockEnd(text, from) {
  const open = text.indexOf("{", from);
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    if (text[i] === "{") depth += 1;
    else if (text[i] === "}" && (depth -= 1) === 0) return i + 1;
  }
  throw new Error("unbalanced braces in the legacy :root block");
}

function split(source) {
  const body = source.startsWith(TOKENS_IMPORT) ? source.slice(TOKENS_IMPORT.length).replace(/^\n/, "") : source;
  const sections = [...body.matchAll(SECTION)];
  if (sections.length === 0) throw new Error("no `/* ---- Name ---- */` sections found");
  const preamble = body.slice(0, sections[0].index);

  // The legacy layer: the header comment, `:root { … }` and its dark block.
  const root = preamble.search(/^:root \{/m);
  if (root < 0) throw new Error("no `:root {` block before the first section");
  let end = blockEnd(preamble, root);
  const dark = preamble.slice(end).match(/^\s*@media \(prefers-color-scheme: dark\) \{/);
  if (dark) end = blockEnd(preamble, end + dark[0].length - 1);
  const parts = [
    { name: "legacy", text: `${preamble.slice(0, end)}\n` },
    { name: "base", text: preamble.slice(end).replace(/^\n+/, "") },
  ];
  for (const [i, match] of sections.entries()) {
    const stop = i + 1 < sections.length ? sections[i + 1].index : body.length;
    parts.push({ name: fileFor(match[1]), text: body.slice(match.index, stop) });
  }
  const names = parts.map((part) => part.name);
  const repeated = names.find((name, i) => names.indexOf(name) !== i);
  if (repeated) throw new Error(`two sections map to ${repeated}.css: give one its own name in SURFACES`);

  // The pieces joined in order must be the stylesheet that was split.
  const joined = parts[0].text.slice(0, -1) + "\n" + parts.slice(1).map((part) => part.text).join("");
  if (joined.replace(/\n+/g, "\n") !== body.replace(/\n+/g, "\n")) throw new Error("the split pieces do not join back into styles.css");
  return parts;
}

function main() {
  const source = readFileSync(INDEX, "utf8");
  if (/^@import "\.\/styles\/legacy\.css";$/m.test(source)) {
    console.error("src/styles.css is already split (it imports the legacy layer). Run this on the single stylesheet.");
    process.exit(1);
  }
  if (!existsSync(resolve(DIR, "tokens.css"))) throw new Error("src/styles/tokens.css is missing");
  const parts = split(source);
  for (const { name, text } of parts) {
    const header = HEADERS[name] ?? "";
    writeFileSync(resolve(DIR, `${name}.css`), header + (text.endsWith("\n") ? text : `${text}\n`));
  }
  const imports = ["tokens", ...parts.map((part) => part.name)].map((name) => `@import "./styles/${name}.css";`);
  writeFileSync(
    INDEX,
    [
      "/* fleet-board UI styles (DESIGN.md): the tokens, the legacy layer, the base",
      "   rules and one file per surface, in cascade order. Split from the single",
      "   stylesheet by scripts/split-styles.mjs; edit the files under styles/. */",
      ...imports,
      "",
    ].join("\n"),
  );
  console.log(`Split src/styles.css into ${parts.length} files under src/styles/. Next: node lint/ratchet.mjs --init`);
}

main();
