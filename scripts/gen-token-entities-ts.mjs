#!/usr/bin/env node
// Generates crates/board-ui/web/src/tokenEntities.ts, the web's table of HTML
// character references for the token redactor, from the
// daemon's table, crates/board-core/src/secret/entities.rs (made by
// scripts/gen-token-entities.py). One source for both sides.
//
// The web table is pruned to keep the first load small. A reference written
// with `;` is left out when every character of its value, after NFKC, is
// non-ASCII and visible (not white space, not an invisible character): such a
// value reads as the reference written out (`&`, letters, `;`) does, as
// characters that end a token and start no reference or escape. A reference
// is kept when a reference without `;` (LEGACY) starts its name and that one
// is not left out, as the decoder falls back to it. Every LEGACY entry is
// kept. This script runs NFKC with Node's ICU data.
//
// It writes two files: tokenEntities.ts, the tables, which the redactor
// loads in a lazy chunk on the first named reference it meets, and
// tokenEntityLimits.ts, two numbers the first load needs before that chunk
// arrives: the longest name, and the longest value after NFKC (in code
// points), which bounds how many token characters a reference not yet read
// can stand for.
//
// Usage: node scripts/gen-token-entities-ts.mjs [--check] [entities.rs] [out.ts] [limits.ts]
// With --check (scripts/build-ui.sh runs it), it writes nothing and fails
// when either file is not what it would write; it passes, and says so, when
// entities.rs is absent (the Rust table lands with PR #173).
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2);
const check = args[0] === "--check";
if (check) args.shift();
const input = args[0] ?? join(root, "crates/board-core/src/secret/entities.rs");
const output = args[1] ?? join(root, "crates/board-ui/web/src/tokenEntities.ts");
const limitsOutput = args[2] ?? join(root, "crates/board-ui/web/src/tokenEntityLimits.ts");
if (check && !existsSync(input)) {
  console.log(`token entities: skipped, no ${input} (it lands with PR #173)`);
  process.exit(0);
}
const source = readFileSync(input, "utf8");

/** The entries of the Rust table `name`, as [name, value] in table order. */
function table(name) {
  const start = source.indexOf(`const ${name}: &[(&str, &str)] = &[`);
  const end = source.indexOf("\n];", start);
  if (start < 0 || end < 0) throw new Error(`no table ${name} in ${input}`);
  const unescape = (value) =>
    value.replace(/\\u\{([0-9A-Fa-f]+)\}|\\(.)/g, (_, hex, char) => {
      if (hex !== undefined) return String.fromCodePoint(parseInt(hex, 16));
      const known = { n: "\n", t: "\t", r: "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'" }[char];
      if (known === undefined) throw new Error(`unknown escape \\${char}`);
      return known;
    });
  const rows = [];
  for (const line of source.slice(start, end).split("\n").slice(1)) {
    const m = /^\s*\("([A-Za-z0-9]+)", "((?:[^"\\]|\\.)*)"\),$/.exec(line);
    if (m === null) throw new Error(`unparsed line in ${name}: ${line}`);
    rows.push([m[1], unescape(m[2])]);
  }
  return rows;
}

const named = table("NAMED");
const legacy = table("LEGACY");
const maxName = Number(/const MAX_NAME: usize = (\d+);/.exec(source)?.[1]);
if (!(maxName > 0) || named.length < 2000 || legacy.length < 100) throw new Error("the Rust table looks wrong");

const INVISIBLE = /[\p{Cf}\p{Default_Ignorable_Code_Point}\p{Mn}\p{Me}\s￼﷐]/u;
/** Whether `value` reads as a reference written out does (the rule above). */
const inert = (value) => [...value].every((char) => [...char.normalize("NFKC")].every((m) => (m.codePointAt(0) ?? 0) > 0x7f && !INVISIBLE.test(m)));
const fallbacks = legacy.filter(([, value]) => !inert(value)).map(([name]) => name);
const kept = named.filter(([name, value]) => !inert(value) || fallbacks.some((prefix) => name.startsWith(prefix)));
// The redactor's pending rule (safeLinks.ts) counts each reference not yet
// read as at most this many token characters, plus its length as written
// (a reference without `;` leaves the rest of its name as letters). This is
// the real maximum over the kept values: 3 on the current table.
const maxValue = Math.max(...[...kept, ...legacy].map(([, value]) => [...Array.from(value, (char) => char.normalize("NFKC")).join("")].length));
if (!(maxValue >= 1 && maxValue <= maxName)) throw new Error(`the longest value after NFKC (${maxValue}) looks wrong`);

/** Entries as `name;value`, joined by spaces (in no name or value), as an ASCII JS string. */
const encode = (rows) => {
  for (const [, value] of rows) if (value.includes(" ")) throw new Error("a value holds a space");
  const joined = rows.map(([name, value]) => `${name};${value}`).join(" ");
  return JSON.stringify(joined).replace(/[^\x20-\x7e]/g, (c) => `\\u${c.charCodeAt(0).toString(16).padStart(4, "0")}`);
};

const generated = `// Generated by scripts/gen-token-entities-ts.mjs from crates/board-core/src/secret/entities.rs
// Do not edit: run the script again. ${kept.length} of the ${named.length} references with \`;\`
// (the others read as written; the script says why) and all ${legacy.length} without it. A lazy
// chunk: safeLinks.ts loads it on the first named reference it meets.

/** References written with \`;\`: \`name;value\`, joined by spaces. */
export const NAMED = ${encode(kept)};

/** References HTML also reads without a \`;\`, in the daemon's order (the first that starts a name wins): \`name;value\`, joined by spaces. */
export const LEGACY = ${encode(legacy)};
`;
const limits = `// Generated by scripts/gen-token-entities-ts.mjs from crates/board-core/src/secret/entities.rs
// Do not edit: run the script again. In the first load; the tables
// (tokenEntities.ts) are a lazy chunk.

/** The longest name of a reference with \`;\`. */
export const MAX_NAME = ${maxName};

/** The longest value of a kept reference, in code points after NFKC. */
export const MAX_VALUE = ${maxValue};
`;
if (check) {
  for (const [path, content] of [[output, generated], [limitsOutput, limits]]) {
    if (!existsSync(path) || readFileSync(path, "utf8") !== content) {
      console.error(`token entities: ${path} is not what scripts/gen-token-entities-ts.mjs makes from ${input}; run the script again`);
      process.exit(1);
    }
  }
  console.log(`token entities: ${output} and ${limitsOutput} match ${input}`);
  process.exit(0);
}
writeFileSync(output, generated);
writeFileSync(limitsOutput, limits);
console.log(`${output}: ${kept.length} of ${named.length} named, ${legacy.length} legacy; longest value ${maxValue}`);
