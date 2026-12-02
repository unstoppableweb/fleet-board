#!/usr/bin/env bash
# Builds the web UI into crates/board-ui/web/dist (embedded by the next
# `cargo build`): clean install, typecheck, design lint (DESIGN.md,
# docs/design/lint.md), unit tests, Vite build, budget. Also builds the
# primitives' catalogue into dist-catalogue/ (never shipped, never embedded):
# the e2e kit spec (e2e/tests/ui-kit.spec.ts) and the screenshots load it.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
web="$root/crates/board-ui/web"

cd "$web"
npm ci --no-audit --no-fund
npx tsc --noEmit -p tsconfig.json
(cd lint && npm ci --no-audit --no-fund)
node lint/ratchet.mjs
node lint/check-disables.mjs
# The redactor's entity table matches the daemon's (skipped until
# crates/board-core/src/secret/entities.rs lands with #173).
node "$root/scripts/gen-token-entities-ts.mjs" --check
npx vitest run
npx vite build
# The module graph leaves dist after the budget check, also when the check
# fails, so the next `cargo build` never embeds it (it is neither embedded
# nor served); kept beside dist, where a rerun of the check finds it.
budget=0
"$root/scripts/check-ui-budget.sh" "$web/dist" || budget=$?
rm -rf "$web/dist-manifest"
mkdir -p "$web/dist-manifest"
mv "$web/dist/.vite/manifest.json" "$web/dist-manifest/manifest.json"
rmdir "$web/dist/.vite"
((budget == 0)) || exit "$budget"
npx vite build --config vite.catalogue.config.ts --logLevel error
echo "UI built: $web/dist (rebuild boardd to embed it)"
