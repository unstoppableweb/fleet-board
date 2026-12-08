#!/usr/bin/env bash
# Checks the web UI's size budgets (ARCHITECTURE §8.2), gzipped at level 9
# by Node's zlib (scripts/ui-size.mjs), the same compressor on a Mac and on
# CI, so both measure the same bundle the same.
#
# The user-facing guards (what a user loads):
# - first load: the entry script and stylesheet that dist/index.html
#   references, plus every file it preloads (<link rel="modulepreload">,
#   <link rel="preload">), at most UI_BUDGET_KB (default 80). This cap is the
#   owner's (2026-11-13), and only the owner changes it;
# - task open: what a typical task open loads (the first load, the board
#   view, the task panel, its lazy sections and the comment box), at most
#   160 KB. It is measured, not listed: the Playwright case "a typical task
#   open loads at most 160 KB …" (e2e/tests/item-detail.spec.ts) gzips every
#   script and stylesheet the page fetches and checks the sum in CI. Here the
#   task panel's static closure (the first load plus UI_TASK_PANEL, default
#   src/views/ItemPanel.tsx, and every chunk and stylesheet it imports
#   statically, from Vite's module graph: dist/.vite/manifest.json,
#   scripts/ui-graph.mjs) and its full reach (with every lazy section, editor
#   and dialog it can load) are printed, not checked.
#
# The growth guards:
# - each lazy chunk: every JS or CSS file that index.html doesn't reference,
#   at most UI_CHUNK_BUDGET_KB (default 40), so no one surface grows too big;
# - total: every JS and CSS file in dist, at most UI_TOTAL_BUDGET_KB (default
#   288). This is only a growth alarm: it counts code no user loads at once,
#   and the overhead of splitting (each chunk compresses alone and carries
#   import glue: the same code as one bundle measured 205,674 B against
#   230,954 B split, on 2026-11-15). It does not measure what a user loads.
#
# The total cap (the UI budget plan, agreed by the
# orchestrator 2026-11-15): 288 KB (294,912 B) from 2026-11-15, raised once
# for Linear Visual Parity's phases 2 and 3 (about 40 KB), with main at
# 231,132 B (first load 69,487 B; a typical task open 154,751 B; largest
# chunk 35,756 B). The trim pass found no saving that keeps every surface's
# load: no module is in two chunks, and merging the shared lazy chunks
# (Markdown, the menu kit, mentions) makes the inbox, the create form or
# settings load 19 to 36 KB more, because no two of them share importers.
# Measured again
# before phase 4, and each raise goes to the orchestrator first. Earlier:
# 240 KB from 2026-11-15, 208 KB, 192 KB, 184 KB and 168 KB from 2026-11-14,
# 160 KB from 2026-11-13 (raised from 144 KB), each as features landed.
# The design lint and its ratchet are not traded for budget.
# Lazy chunks (JS and CSS that index.html doesn't reference) are listed
# separately. Fails when a checked budget is exceeded, when index.html
# references a file that isn't in dist, or when the module graph is missing.
set -euo pipefail

budget_kb="${UI_BUDGET_KB:-80}"
total_budget_kb="${UI_TOTAL_BUDGET_KB:-288}"
main_total_bytes="${UI_MAIN_TOTAL_BYTES:-}"
reviewed_delta_bytes="${UI_REVIEWED_DELTA_BYTES:-}"
chunk_budget_kb="${UI_CHUNK_BUDGET_KB:-40}"
task_panel="${UI_TASK_PANEL:-src/views/ItemPanel.tsx}"
dist="${1:-$(cd "$(dirname "$0")/.." && pwd)/crates/board-ui/web/dist}"
index="$dist/index.html"

if [[ ! -f "$index" ]]; then
  echo "check-ui-budget: $index not found; run scripts/build-ui.sh" >&2
  exit 1
fi
for kb in "$budget_kb" "$total_budget_kb" "$chunk_budget_kb"; do
  if [[ ! "$kb" =~ ^[0-9]+$ ]]; then
    echo "check-ui-budget: budgets must be whole kilobytes, got '$kb'" >&2
    exit 1
  fi
done

total_limit=$((total_budget_kb * 1024))
total_cap_label="$total_limit B = $total_budget_kb KB"
required_total_room=0
if [[ -n "$main_total_bytes" || -n "$reviewed_delta_bytes" ]]; then
  if [[ ! "$main_total_bytes" =~ ^(0|[1-9][0-9]{0,8})$ ||
        ! "$reviewed_delta_bytes" =~ ^(0|-?[1-9][0-9]{0,8})$ ]]; then
    echo "check-ui-budget: set both UI_MAIN_TOTAL_BYTES and UI_REVIEWED_DELTA_BYTES to decimal byte counts (main must be nonnegative)" >&2
    exit 1
  fi
  reviewed_total=$((main_total_bytes + reviewed_delta_bytes))
  if ((reviewed_total < 0)); then
    echo "check-ui-budget: main total plus reviewed delta cannot be negative" >&2
    exit 1
  fi
  required_total_room=100
  total_limit=$((reviewed_total + required_total_room))
  total_cap_label="$total_limit B from main $main_total_bytes B + reviewed delta ($reviewed_delta_bytes B) + $required_total_room B"
fi

scripts="$(cd "$(dirname "$0")" && pwd)"
gz_size() { node "$scripts/ui-size.mjs" "$1" | cut -d' ' -f1; }

# The files the first load fetches: <script src> and <link href> for
# stylesheets, module preloads and preloads, as paths relative to dist.
first_load=()
while IFS= read -r ref; do
  [[ -n "$ref" ]] && first_load+=("$ref")
done < <(perl -0ne '
  while (/<script\b[^>]*\bsrc\s*=\s*"([^"]+)"/gi) { print "$1\n" }
  while (/<link\b([^>]*)>/gi) {
    my $attrs = $1;
    next unless $attrs =~ /\brel\s*=\s*"([^"]*)"/i;
    my $rel = lc $1;
    next unless $rel =~ /\b(stylesheet|modulepreload|preload)\b/;
    print "$1\n" if $attrs =~ /\bhref\s*=\s*"([^"]+)"/i;
  }' "$index" | sed -e 's|^\./||' -e 's|^/||' | sort -u)

if ((${#first_load[@]} == 0)); then
  echo "check-ui-budget: $index references no script or stylesheet" >&2
  exit 1
fi

first_total=0
echo "First load (referenced or preloaded by index.html):"
for ref in "${first_load[@]}"; do
  if [[ "$ref" == *://* || ! -f "$dist/$ref" ]]; then
    echo "check-ui-budget: index.html references $ref, which is not a file in dist" >&2
    exit 1
  fi
  size=$(gz_size "$dist/$ref")
  first_total=$((first_total + size))
  printf '  %8d B gz  %s\n' "$size" "$ref"
done

all_total=0
lazy_total=0
lazy_lines=()
largest=0
largest_file=""
over_chunks=()
chunk_limit=$((chunk_budget_kb * 1024))
while IFS= read -r -d '' file; do
  rel="${file#"$dist"/}"
  size=$(gz_size "$file")
  all_total=$((all_total + size))
  is_first=0
  for ref in "${first_load[@]}"; do
    [[ "$ref" == "$rel" ]] && is_first=1 && break
  done
  if ((is_first == 0)); then
    lazy_total=$((lazy_total + size))
    lazy_lines+=("$(printf '  %8d B gz  %s' "$size" "$rel")")
    if ((size > largest)); then
      largest=$size
      largest_file=$rel
    fi
    if ((size > chunk_limit)); then over_chunks+=("$rel ($size B)"); fi
  fi
done < <(find "$dist" -type f \( -name '*.js' -o -name '*.css' \) -print0 | sort -z)

echo "Lazy chunks (loaded on demand):"
if ((${#lazy_lines[@]} == 0)); then
  echo "  (none)"
else
  printf '%s\n' "${lazy_lines[@]}"
fi

limit=$((budget_kb * 1024))
echo "UI first load: $first_total B gzipped JS + CSS (budget $limit B = $budget_kb KB)"
echo "UI lazy chunks: $lazy_total B gzipped"
echo "UI total: $all_total B gzipped JS + CSS (cap $total_cap_label)"
echo "UI largest lazy chunk: $largest B gzipped, $largest_file (cap $chunk_limit B = $chunk_budget_kb KB each)"

# Where the build left the module graph: in dist (right after `vite build`),
# or beside it (scripts/build-ui.sh moves it out once checked), so a rerun
# after a build checks the same graph (PR #133 review run 1).
manifest="$dist/.vite/manifest.json"
[[ -f "$manifest" ]] || manifest="$(dirname "$dist")/dist-manifest/manifest.json"
if [[ ! -f "$manifest" ]]; then
  echo "check-ui-budget: no module graph ($dist/.vite/manifest.json or dist-manifest/manifest.json beside dist; vite.config.ts writes it, run scripts/build-ui.sh)" >&2
  exit 1
fi
graph="$(node "$scripts/ui-graph.mjs" "$dist" "$task_panel" "$manifest")"
task_open=$(awk '$1 == "open" { print $2 }' <<<"$graph")
task_reach=$(awk '$1 == "reach" { print $2 }' <<<"$graph")
echo "UI task panel static closure: $task_open B gzipped (first load + $task_panel and its static imports; not checked: the typical open is, in the e2e)"
echo "UI task panel reach: $task_reach B gzipped (with every lazy section, editor and dialog it can load; not checked)"

status=0
if ((first_total > limit)); then
  echo "check-ui-budget: first load over budget by $((first_total - limit)) bytes" >&2
  status=1
fi
if ((all_total > total_limit)); then
  echo "check-ui-budget: total over the cap by $((all_total - total_limit)) bytes" >&2
  status=1
elif ((total_limit - all_total < required_total_room)); then
  echo "check-ui-budget: total leaves $((total_limit - all_total)) B of room; needs $required_total_room B" >&2
  status=1
fi
# `${a[@]+...}`: an empty array under `set -u` in the bash a Mac ships (3.2).
for over in ${over_chunks[@]+"${over_chunks[@]}"}; do
  echo "check-ui-budget: lazy chunk over the $chunk_budget_kb KB cap: $over" >&2
  status=1
done

exit "$status"
