#!/usr/bin/env node
// Design-lint disable ban (docs/design/lint.md). Fails on a comment that
// turns a design rule off (`eslint-disable…` or `stylelint-disable…`
// naming a rule below, or naming no rule at all) in the web UI's sources,
// unless lint/disable-allowlist.json lists that file and rule;
// and on an allowlist entry whose comment is gone, so the list only
// shrinks. Run from crates/board-ui/web (build-ui.sh does).
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const LINT = dirname(fileURLToPath(import.meta.url));
const WEB = resolve(LINT, "..");
const REPO = resolve(WEB, "../../..");
const ALLOWLIST = "crates/board-ui/web/lint/disable-allowlist.json";

/** The rules the design lint enforces; a disable naming one of them needs an allowlist entry. */
const DESIGN_RULE =
  /^(?:fleet\/|fleet-design\/|solid\/(?:style-prop|no-innerhtml)$|color-no-hex$|color-named$|function-disallowed-list$|declaration-property-value-(?:allowed|disallowed)-list$)/;
// A disable comment, its rule list read to the end of the comment (a block
// comment may list rules over several lines; a line comment ends at the
// line). Also an inline ESLint config comment (`/* eslint rule: "off" */`),
// which ESLint ignores here (`noInlineConfig`) but which says the same.
const BLOCK = /\/\*([\s\S]*?)\*\//g;
const LINE = /\/\/([^\n]*)/g;
const DISABLE = /^\s*(?:eslint|stylelint)-disable(?:-next-line|-line)?(?:\s([\s\S]*))?$/;
const INLINE_CONFIG = /^\s*eslint\s+([\s\S]*)$/;
const SOURCE = /\.(?:css|tsx?)$/;

function sources(dir) {
  const files = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) files.push(...sources(path));
    else if (SOURCE.test(entry.name) && !/\.(?:scratch\.)?test\.ts$/.test(entry.name)) files.push(path);
  }
  return files;
}

/** `file::rule` → line, for every design-rule disable; a disable without rules is `*`. */
export function scan(files) {
  const found = new Map();
  for (const file of files) {
    const text = readFileSync(file, "utf8");
    if (!text.includes("eslint") && !text.includes("stylelint")) continue;
    for (const match of [...text.matchAll(BLOCK), ...text.matchAll(LINE)]) {
      const comment = match[1];
      let rules;
      const disable = DISABLE.exec(comment);
      const inline = disable ? null : INLINE_CONFIG.exec(comment);
      if (disable) {
        const named = (disable[1] ?? "").split("--")[0].split(/[\s,]+/).filter(Boolean);
        rules = named.length === 0 ? ["*"] : named.filter((rule) => DESIGN_RULE.test(rule));
      } else if (inline) {
        rules = [...inline[1].matchAll(/([@\w/-]+)\s*:/g)].map((m) => m[1]).filter((rule) => DESIGN_RULE.test(rule));
      } else continue;
      const line = text.slice(0, match.index).split("\n").length;
      for (const rule of rules) {
        const key = `${relative(REPO, file)}::${rule}`;
        if (!found.has(key)) found.set(key, line);
      }
    }
  }
  return found;
}

export function problems(found, allowlist) {
  const allowed = new Set((allowlist.allowed ?? []).map((entry) => `${entry.file}::${entry.rule}`));
  const lines = [];
  for (const [key, line] of found) {
    if (allowed.has(key)) continue;
    const [file, rule] = key.split("::");
    lines.push(`${file}:${line} disables ${rule === "*" ? "every rule" : rule}`);
  }
  for (const key of allowed) {
    if (found.has(key)) continue;
    const [file, rule] = key.split("::");
    lines.push(`${ALLOWLIST}: ${file} no longer disables ${rule}; remove the entry`);
  }
  return lines;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const allowlist = JSON.parse(readFileSync(resolve(REPO, ALLOWLIST), "utf8"));
  const lines = problems(scan(sources(resolve(WEB, "src"))), allowlist);
  if (lines.length === 0) {
    console.log("Design lint disables: every disable is on the allowlist.");
  } else {
    console.error(`Design lint disables: ${lines.length} problem(s).\n`);
    for (const line of lines) console.error(`  ${line}`);
    console.error(`\nA design rule is not turned off in code: use a token or a class. An agreed exception goes in ${ALLOWLIST} with a reason (docs/design/lint.md).`);
    process.exit(1);
  }
}
