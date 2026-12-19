#!/usr/bin/env node
// The task-open set for the UI budget (scripts/check-ui-budget.sh), read
// from Vite's manifest (dist/.vite/manifest.json), never from a list of
// files: the first load (index.html and every chunk it imports statically)
// plus the task panel's chunk and every chunk and stylesheet it imports
// statically, which is what must load before the panel can render. The
// panel's own lazy sections and on-demand editors and dialogs load after it
// (its dynamic imports); `reach` adds them all, for information.
// Sizes are gzip level 9 by Node's zlib, as scripts/ui-size.mjs measures.
//
//   node scripts/ui-graph.mjs <dist> <panel source> [<manifest>]
//   (the manifest defaults to <dist>/.vite/manifest.json)
//   prints "open <bytes> <files>" and "reach <bytes> <files>", then one
//   "file <bytes> <path>" line per task-open file
import { readFileSync } from "node:fs";
import { gzipSync } from "node:zlib";

const [dist, panel, manifestPath = `${dist}/.vite/manifest.json`, ...preloads] = process.argv.slice(2);
if (dist === undefined || panel === undefined) {
  console.error("usage: node scripts/ui-graph.mjs <dist> <panel source>");
  process.exit(2);
}
const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
if (manifest[panel] === undefined) {
  console.error(`ui-graph: ${panel} is not in the manifest`);
  process.exit(1);
}
const gz = (file) => gzipSync(readFileSync(`${dist}/${file}`), { level: 9 }).length;

/**
 * Every manifest key `keys` reach through static imports (and dynamic ones
 * with `dynamic`), past the keys already in `from` (not walked again: the
 * entry's own lazy chunks are not the panel's).
 */
function closure(keys, dynamic, from = new Set()) {
  const seen = new Set(from);
  const walk = (key) => {
    if (seen.has(key)) return;
    seen.add(key);
    const entry = manifest[key];
    if (entry === undefined) return;
    for (const next of entry.imports ?? []) walk(next);
    if (dynamic) for (const next of entry.dynamicImports ?? []) walk(next);
  };
  for (const key of keys) walk(key);
  return seen;
}

/** The JS and CSS files of `keys`, each once, with their sizes. */
function files(keys) {
  const out = new Map();
  for (const key of keys) {
    const entry = manifest[key];
    if (entry === undefined) continue;
    for (const file of [entry.file, ...(entry.css ?? [])]) if (!out.has(file)) out.set(file, gz(file));
  }
  return out;
}

const first = closure(["index.html"], false);
const navigation = "src/views/LeftNav.tsx";
if (!manifest[navigation]) {
  console.error(`ui-graph: ${navigation} is not in the manifest`);
  process.exit(1);
}
const docked = files(closure([navigation], false, first));
for (const file of preloads) if (!docked.has(file)) docked.set(file, gz(file));
const open = files(closure([panel], false, first));
const reach = files(closure([panel], true, first));
const total = (map) => [...map.values()].reduce((sum, size) => sum + size, 0);
console.log(`open ${total(open)} ${open.size}`);
console.log(`docked ${total(docked)} ${docked.size}`);
console.log(`reach ${total(reach)} ${reach.size}`);
for (const [file, size] of [...open].sort()) console.log(`file ${size} ${file}`);
