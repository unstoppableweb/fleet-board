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
#   166,977 B plus 7,831 B for the shared navigation shell and 3,393 B for
#   entityDrawings.js. Playwright opens a task with and without a configured
#   icon and checks these limits in CI (e2e/tests/item-detail.spec.ts). Here the
#   task panel's static closure (the first load plus UI_TASK_PANEL, default
#   src/views/ItemPanel.tsx, and every chunk and stylesheet it imports
#   statically, from Vite's module graph: dist/.vite/manifest.json,
#   scripts/ui-graph.mjs) and its full reach (with every lazy section, editor
#   and dialog it can load) are printed, not checked.
#
# The growth guards:
# - each lazy chunk: every JS or CSS file that index.html doesn't reference,
#   at most UI_CHUNK_BUDGET_KB (default 40), with 41,984 B for ItemPanel;
# - total: every JS and CSS file in dist, at most UI_TOTAL_BUDGET_KB (default
#   unset: 384,375 B, about 375.4 KB). This is only a growth alarm: it
#   counts code no user loads at once, and the overhead of splitting (each
#   chunk compresses alone and carries import glue: the same code as one
#   bundle measured 205,674 B against 230,954 B split, on 2026-11-15). It
#   does not measure what a user loads.
#
# The previous cap (368,615 B) was main's measured total (364,381 B),
# plus 4,134 B for the CSV preview, plus 100 B of room.
# The cap before it (365,460 B) was main's measured total (364,699 B),
# plus 661 B for navigation on every page, plus 100 B of room.
# The cap before it (364,813 B) was main's measured total (357,765 B),
# plus the measured increase for Favorites (6,948 B), plus 100 B of room.
# The cap before it (357,865 B) was main's measured total (357,765 B) plus 100 B.
# The cap before it (321,948 B) was main's CI-measured total (321,848 B) plus 100 B.
# The cap before it (321,531 B) was main's CI-measured total (316,293 B),
# plus 5,138 B for task reference links, plus 100 B of room.
# The cap before it (321,783 B) was main's CI-measured total (316,293 B),
# plus 5,390 B for task reference links, plus 100 B of room.
# The cap before it (321,442 B) was main's CI-measured total (316,293 B),
# plus 5,049 B for task reference links, plus 100 B of room.
# The cap before it (321,279 B) was main's CI-measured total (316,293 B),
# plus 4,886 B for task reference links, plus 100 B of room.
# The cap before it (316,393 B) was main's CI-measured total (312,716 B),
# plus 3,577 B for the Unified list layout, plus 100 B of room.
# The cap before it (312,816 B) was main's CI-measured total after the
# description editor font change (311,610 B), plus 1,106 B for the board
# view changes (312,716 B), plus 100 B of room. The cap before it (311,674 B) was
# main's CI-measured total after the Task Activity focus change (311,450 B),
# plus 124 B for the Jump to newest slot, plus 100 B of room. The one before
# that (311,631 B) was main's CI-measured total after Quick open boards
# (311,370 B), plus 161 B for the Unified View page bound, plus 100 B of
# room. The one before that (311,470 B) was main's CI-measured total after
# the sub-task breadcrumb change (310,491 B), plus 879 B for the Boards
# group in Quick open, plus 100 B of room. The one before that (310,591 B) was main's CI-
# measured total after the theme token change (310,352 B), plus 139 B for the parent link in the sub-task
# breadcrumb, plus 100 B of room. The one before that (310,452 B) was main's CI-
# measured total after the hosted board grant recovery (310,317 B), plus 35 B for the theme token contrast change,
# plus 100 B of room. The one before that (310,417 B) was main's CI-measured
# total after the hosted event and history follow-ups (308,880 B), plus 1,437 B for hosted board grant
# recovery in multi-board views, plus 100 B of room. The one before that
# (308,980 B) was main's total after the Jump to newest control (308,122 B),
# plus 758 B for the hosted event and history follow-ups, plus 100 B of
# room. The one before that (308,222 B) was main's total after the hosted
# unavailable states (307,417 B), plus 705 B for the Jump to newest control,
# plus 100 B of room. The one before that (307,517 B) was main's
# total (305,297 B), plus the CI-measured increase for hosted unavailable
# states (2,120 B), plus 100 B of room. The one before that (305,397 B) was
# 305,046 B, plus 251 B for the picker cancel, plus 100 B of room. The cap
# before that (305,146 B) was main's total after the wait marks
# (305,095 B), minus 49 B that the caret fix saves, plus 100 B of room.
# The one before that (305,195 B) was 303,177 B, plus 1,918 B for the wait
# marks, plus 100 B of room. The one before that (303,277 B) allowed 315 B above the cap before that
# (302,862 B), plus 100 B of room. That one was the 2026-12-11 main
# measurement (294,429 B), plus the measured increase of the "Waiting on
# you" view (8,333 B), plus 100 B of room. Before them: the UI budget plan (agreed by the orchestrator
# 2026-11-15) set 288 KB (294,912 B) from 2026-11-15, raised once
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
total_budget_kb="${UI_TOTAL_BUDGET_KB:-}"
chunk_budget_kb="${UI_CHUNK_BUDGET_KB:-40}"
task_panel="${UI_TASK_PANEL:-src/views/ItemPanel.tsx}"
dist="${1:-$(cd "$(dirname "$0")/.." && pwd)/crates/board-ui/web/dist}"
index="$dist/index.html"

if [[ ! -f "$index" ]]; then
  echo "check-ui-budget: $index not found; run scripts/build-ui.sh" >&2
  exit 1
fi
for kb in "$budget_kb" "${total_budget_kb:-0}" "$chunk_budget_kb"; do
  if [[ ! "$kb" =~ ^[0-9]+$ ]]; then
    echo "check-ui-budget: budgets must be whole kilobytes, got '$kb'" >&2
    exit 1
  fi
done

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
item_panel_limit=41984
largest_limit=$chunk_limit
drawing_limit=3393
drawing_size=0
drawing_files=0
drawing_first=0
while IFS= read -r -d '' file; do
  rel="${file#"$dist"/}"
  size=$(gz_size "$file")
  all_total=$((all_total + size))
  is_first=0
  for ref in "${first_load[@]}"; do
    [[ "$ref" == "$rel" ]] && is_first=1 && break
  done
  if [[ "$rel" == assets/entityDrawings-???????.js ]]; then
    drawing_files=$((drawing_files + 1))
    drawing_size=$((drawing_size + size))
    drawing_first=$((drawing_first + is_first))
  fi
  if ((is_first == 0)); then
    asset_limit=$chunk_limit
    if [[ "$rel" == assets/ItemPanel-???????.js ]]; then asset_limit=$item_panel_limit; fi
    lazy_total=$((lazy_total + size))
    lazy_lines+=("$(printf '  %8d B gz  %s' "$size" "$rel")")
    if ((size > largest)); then
      largest=$size
      largest_file=$rel
      largest_limit=$asset_limit
    fi
    if ((size > asset_limit)); then over_chunks+=("$rel ($size B, cap $asset_limit B)"); fi
  fi
done < <(find "$dist" -type f \( -name '*.js' -o -name '*.css' \) -print0 | sort -z)

echo "Lazy chunks (loaded on demand):"
if ((${#lazy_lines[@]} == 0)); then
  echo "  (none)"
else
  printf '%s\n' "${lazy_lines[@]}"
fi

limit=$((budget_kb * 1024))
# The default uses exact bytes. UI_TOTAL_BUDGET_KB overrides it in whole kilobytes.
# The total cap adds 100 B to the measured bundle size of 384,275 B.
total_limit=$((${total_budget_kb:-0} > 0 ? total_budget_kb * 1024 : 384375))
echo "UI first load: $first_total B gzipped JS + CSS (budget $limit B = $budget_kb KB)"
echo "UI lazy chunks: $lazy_total B gzipped"
echo "UI total: $all_total B gzipped JS + CSS (cap $total_limit B)"
echo "UI largest lazy chunk: $largest B gzipped, $largest_file (cap $largest_limit B)"
echo "UI drawing chunk: $drawing_size B gzipped (cap $drawing_limit B)"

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
fi
if ((drawing_files != 1 || drawing_first > 0 || drawing_size > drawing_limit)); then
  echo "check-ui-budget: expected one lazy entityDrawings.js chunk at most $drawing_limit B" >&2
  status=1
fi
# `${a[@]+...}`: an empty array under `set -u` in the bash a Mac ships (3.2).
for over in ${over_chunks[@]+"${over_chunks[@]}"}; do
  echo "check-ui-budget: lazy chunk over its cap: $over" >&2
  status=1
done

exit "$status"
