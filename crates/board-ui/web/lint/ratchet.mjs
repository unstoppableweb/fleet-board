#!/usr/bin/env node
// The design-lint ratchet (docs/design/lint.md). Runs stylelint over
// `src/**/*.css` and ESLint over `src/**/*.{ts,tsx}`, counts the problems
// per file and rule, and compares them with crates/board-ui/web/lint/baseline.json:
//
//   node lint/ratchet.mjs           check: a count above its baseline (or a
//                                   file or rule the baseline doesn't list)
//                                   fails, and so does a count below it, so
//                                   the improvement is locked in
//   node lint/ratchet.mjs --write   lower the baseline to today's counts; it
//                                   never raises one (that fails)
//   node lint/ratchet.mjs --init    rewrite the baseline from scratch; only
//                                   for the stylesheet split, which moves
//                                   counts between files
//   node lint/ratchet.mjs --list [text]
//                                   print every problem (in paths containing
//                                   `text`), to see what a count is made of
//
// Run from crates/board-ui/web (build-ui.sh does).
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ESLint } from "eslint";
import stylelint from "stylelint";

const LINT = dirname(fileURLToPath(import.meta.url));
const WEB = resolve(LINT, "..");
const REPO = resolve(WEB, "../../..");
const BASELINE = resolve(LINT, "baseline.json");
const COMMENT =
  "Design-lint problems allowed per file and rule (docs/design/lint.md). Counts may only go down: a new problem fails `node lint/ratchet.mjs`, and a fixed one fails it until `node lint/ratchet.mjs --write` lowers the count here.";

const found = [];

function add(counts, file, rule, line, text) {
  const key = relative(REPO, file);
  counts[key] ??= {};
  counts[key][rule] = (counts[key][rule] ?? 0) + 1;
  found.push(`${key}:${line} ${rule}: ${text}`);
}

export async function measure() {
  const counts = {};
  // `ignoreDisables`: a `stylelint-disable` comment never hides a problem from the count.
  const css = await stylelint.lint({ files: ["src/**/*.css"], configFile: resolve(LINT, "stylelint.config.mjs"), cwd: WEB, ignoreDisables: true });
  for (const result of css.results) {
    for (const warning of result.warnings) add(counts, result.source, warning.rule, warning.line, warning.text.replace(` (${warning.rule})`, ""));
    for (const problem of result.invalidOptionWarnings ?? []) throw new Error(`stylelint config: ${problem.text}`);
  }
  const eslint = new ESLint({ cwd: WEB, overrideConfigFile: resolve(LINT, "eslint.config.mjs") });
  for (const result of await eslint.lintFiles(["src/**/*.{ts,tsx}"])) {
    for (const message of result.messages) {
      // A comment made inert by `noInlineConfig` is only a notice; the disable check reports the ones that matter.
      if (!message.fatal && message.ruleId === null && message.message.includes("noInlineConfig")) continue;
      if (message.fatal || message.ruleId === null) throw new Error(`${relative(REPO, result.filePath)}:${message.line}: ${message.message}`);
      add(counts, result.filePath, message.ruleId, message.line, message.message);
    }
  }
  return counts;
}

function sorted(counts) {
  const files = {};
  for (const file of Object.keys(counts).sort()) {
    files[file] = {};
    for (const rule of Object.keys(counts[file]).sort()) files[file][rule] = counts[file][rule];
  }
  return files;
}

function readBaseline() {
  try {
    return JSON.parse(readFileSync(BASELINE, "utf8")).files ?? {};
  } catch (error) {
    if (error.code === "ENOENT") return {};
    throw error;
  }
}

function writeBaseline(files) {
  writeFileSync(BASELINE, `${JSON.stringify({ $comment: COMMENT, files: sorted(files) }, null, 2)}\n`);
}

/** Every (file, rule) whose count differs from the baseline: `[file, rule, allowed, actual]`. */
export function compare(baseline, counts) {
  const differences = [];
  const files = new Set([...Object.keys(baseline), ...Object.keys(counts)]);
  for (const file of [...files].sort()) {
    const rules = new Set([...Object.keys(baseline[file] ?? {}), ...Object.keys(counts[file] ?? {})]);
    for (const rule of [...rules].sort()) {
      const allowed = baseline[file]?.[rule] ?? 0;
      const actual = counts[file]?.[rule] ?? 0;
      if (allowed !== actual) differences.push([file, rule, allowed, actual]);
    }
  }
  return differences;
}

async function main() {
  const mode = process.argv[2] ?? "check";
  const counts = await measure();
  if (mode === "--list") {
    const filter = process.argv[3] ?? "";
    for (const line of found) if (line.includes(filter)) console.log(line);
    return;
  }
  if (mode === "--init") {
    writeBaseline(counts);
    console.log(`Design lint: baseline rewritten (${Object.keys(counts).length} files).`);
    return;
  }
  const baseline = readBaseline();
  const differences = compare(baseline, counts);
  const raised = differences.filter(([, , allowed, actual]) => actual > allowed);
  const lowered = differences.filter(([, , allowed, actual]) => actual < allowed);
  if (raised.length > 0) {
    console.error(`Design lint: ${raised.length} new problem count(s) above the baseline.\n`);
    for (const [file, rule, allowed, actual] of raised) console.error(`  ${file}: ${rule} ${allowed} -> ${actual}`);
    console.error("\nFix them with tokens and classes (DESIGN.md, docs/design/lint.md). The baseline only goes down.");
    console.error("To see them: node lint/ratchet.mjs --list <file>");
    process.exit(1);
  }
  if (mode === "--write") {
    writeBaseline(counts);
    console.log(`Design lint: baseline lowered (${lowered.length} count(s)).`);
    return;
  }
  if (lowered.length > 0) {
    console.error(`Design lint: ${lowered.length} count(s) went down. Lock the improvement in: node lint/ratchet.mjs --write\n`);
    for (const [file, rule, allowed, actual] of lowered) console.error(`  ${file}: ${rule} ${allowed} -> ${actual}`);
    process.exit(1);
  }
  const total = Object.values(counts).reduce((sum, rules) => sum + Object.values(rules).reduce((a, b) => a + b, 0), 0);
  console.log(`Design lint: at the baseline (${total} legacy problem(s) left in ${Object.keys(counts).length} file(s)).`);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) await main();
