#!/usr/bin/env node
// Gzipped sizes for the UI budget (scripts/check-ui-budget.sh), from one
// compressor everywhere: Node's zlib at level 9, so a Mac and CI measure the
// same bundle the same, instead of each system's own gzip.
//
//   node scripts/ui-size.mjs <file>...   prints "<bytes> <file>" per file
import { readFileSync } from "node:fs";
import { gzipSync } from "node:zlib";

const files = process.argv.slice(2);
if (files.length === 0) {
  console.error("usage: node scripts/ui-size.mjs <file>...");
  process.exit(2);
}
for (const file of files) {
  console.log(`${gzipSync(readFileSync(file), { level: 9 }).length} ${file}`);
}
