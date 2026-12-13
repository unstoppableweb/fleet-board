#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: scripts/ui-screenshots.sh <absolute-out-dir>" >&2
  exit 2
fi

out_dir="$1"
if [[ "$out_dir" != /* ]]; then
  echo "The screenshot output directory must be absolute: $out_dir" >&2
  exit 2
fi

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
e2e_dir="$repo_root/e2e"
mkdir -p "$out_dir"

if [[ ! -d "$e2e_dir/node_modules" ]]; then
  (cd "$e2e_dir" && npm ci)
fi

if ! (cd "$e2e_dir" && node --input-type=module -e 'import { chromium } from "@playwright/test"; import { existsSync } from "node:fs"; if (!existsSync(chromium.executablePath())) process.exit(1);'); then
  echo "Playwright Chromium is missing. Install it with: cd e2e && npx playwright install chromium" >&2
  exit 1
fi

# The primitives' catalogue is its own build (never shipped): the catalogue shots load it.
(cd "$repo_root/crates/board-ui/web" && npx vite build --config vite.catalogue.config.ts --logLevel error)

(cd "$e2e_dir" && UI_SHOTS_DIR="$out_dir" npx playwright test)

for filename in board.png board-live-update.png board-after-drag.png board-label-filter.png \
  board-instructions.png board-projects.png board-join.png board-dark.png board-projects-dark.png \
  inbox-badge.png inbox-panel.png inbox-message.png inbox-panel-dark.png inbox-message-dark.png \
  item-detail.png item-detail-history.png item-pickers.png item-steal-confirm.png item-description-edit.png settings-menu.png \
  drop-message.png instructions-rendered.png instructions-editor.png item-detail-dark.png \
  instructions-editor-dark.png board-settings.png board-settings-statuses.png board-settings-dark.png \
  board-prs.png board-pr-filter.png item-prs.png item-detail-prs.png find-pr.png \
  board-prs-dark.png board-pr-filter-dark.png item-prs-dark.png item-detail-prs-dark.png find-pr-dark.png \
  item-activity.png item-activity-diff.png board-activity.png board-activity-handoff.png \
  item-activity-dark.png board-activity-dark.png \
  board-blocked.png item-dependencies.png board-blocked-dark.png item-dependencies-dark.png \
  item-cross-board-deps.png item-cross-board-deps-dark.png \
  item-subscription-level.png item-subscription-level-dark.png \
  waiting-on-you.png item-waiting.png waiting-on-you-dark.png item-waiting-dark.png \
  waiting-view.png waiting-view-dark.png waiting-view-narrow.png waiting-view-narrow-item.png \
  item-attachments.png item-comment-files.png item-attachments-dark.png item-comment-files-dark.png \
  item-attachment-preview.png item-attachment-preview-dark.png \
  item-comment-mention-menu.png item-comment-mention.png item-comment-mention-menu-dark.png item-comment-mention-dark.png \
  item-move-board.png item-move-board-dark.png \
  ui-catalogue.png ui-menu.png ui-confirm.png ui-catalogue-dark.png ui-menu-dark.png ui-confirm-dark.png \
  shell-board-360.png shell-unified-360.png shell-picker-360.png shell-board-390.png \
  shell-unified-390.png shell-picker-390.png shell-board-768.png shell-unified-768.png \
  shell-picker-768.png shell-board-1280.png shell-unified-1280.png shell-picker-1280.png \
  shell-more-390.png shell-board-360-dark.png shell-unified-360-dark.png shell-picker-360-dark.png \
  shell-board-390-dark.png shell-unified-390-dark.png shell-picker-390-dark.png \
  shell-board-768-dark.png shell-unified-768-dark.png shell-picker-768-dark.png \
  shell-board-1280-dark.png shell-unified-1280-dark.png shell-picker-1280-dark.png \
  shell-more-390-dark.png \
  panel-360.png panel-feed-360.png panel-390.png panel-feed-390.png panel-768.png panel-feed-768.png \
  panel-1280.png panel-feed-1280.png panel-360-dark.png panel-feed-360-dark.png panel-390-dark.png \
  panel-feed-390-dark.png panel-768-dark.png panel-feed-768-dark.png panel-1280-dark.png \
  panel-feed-1280-dark.png \
  peek-360.png peek-390.png peek-768.png peek-1280.png \
  peek-360-dark.png peek-390-dark.png peek-768-dark.png peek-1280-dark.png \
  overlay-create-360.png overlay-dep-picker-360.png overlay-mark-duplicate-360.png \
  overlay-move-board-360.png overlay-create-390.png overlay-dep-picker-390.png \
  overlay-mark-duplicate-390.png overlay-move-board-390.png overlay-create-768.png \
  overlay-dep-picker-768.png overlay-mark-duplicate-768.png overlay-move-board-768.png \
  overlay-create-1280.png overlay-dep-picker-1280.png overlay-mark-duplicate-1280.png \
  overlay-move-board-1280.png overlay-create-360-dark.png overlay-dep-picker-360-dark.png \
  overlay-mark-duplicate-360-dark.png overlay-move-board-360-dark.png overlay-create-390-dark.png \
  overlay-dep-picker-390-dark.png overlay-mark-duplicate-390-dark.png \
  overlay-move-board-390-dark.png overlay-create-768-dark.png overlay-dep-picker-768-dark.png \
  overlay-mark-duplicate-768-dark.png overlay-move-board-768-dark.png overlay-create-1280-dark.png \
  overlay-dep-picker-1280-dark.png overlay-mark-duplicate-1280-dark.png \
  overlay-move-board-1280-dark.png; do
  path="$out_dir/$filename"
  if [[ ! -s "$path" ]]; then
    echo "Screenshot is missing or empty: $path" >&2
    exit 1
  fi
  echo "$path"
done
