# Web UI posture

Authoritative for work on the web UI (`crates/board-ui/web`), its embedding
(`crates/board-ui`), its serving (`crates/board-http/src/assets.rs`) and its
headless tests (`e2e/`). Read `docs/agents/rust.md` too for the Rust side, and
ARCHITECTURE §5 (event application rules), §8.2 (the UI) and §9 (security).

## Rule zero: never a visible window

Agents often share a desktop that is in use. Everything runs headless: Playwright with
headless Chromium only. Never `--headed`, `--ui`, `--debug`, `page.pause()`,
`npx playwright show-report`/`show-trace`, `open`/`xdg-open` on a URL, or a
`vite dev`/`vite preview` that opens a browser (the config sets
`open: false`). Inspect results through test output, `e2e/test-results/` and
PNGs written by `scripts/ui-screenshots.sh`.

## Layout

| Path | What |
|---|---|
| `crates/board-ui/web/src/api/` | `types.ts` (wire types, protocol 4, snake_case as serialized), `client.ts` (token, `hello`'s signed-in agent and manifest, `rpc`, `ApiError`, the `X-Board-Unread` hook, `uploadAttachment` and `downloadAttachment`), `sse.ts` (fetch-based SSE parser and reconnecting stream, for the board stream and the private inbox stream) |
| `crates/board-ui/web/src/store/` | `board.ts` (normalised store of one board view: one item kind, the label catalog, the signed-in agent's membership, the task view's project list) and `controller.ts` (snapshot, events, paging, optimistic moves, membership reads, `join_board`): framework-agnostic, unit-tested; `inbox.ts` (the signed-in agent's loaded messages, read state and unread count) and `inboxController.ts` (`list_inbox` paging, `inbox_counts`, private stream events, `read_messages`, `mark_read`, sender names, ref links), unit-tested the same way; `item.ts` (one item's card, description and links, comments and history, with the version and seq rules below) and `itemController.ts` (`get_item`, comment and history paging, the panel's writes, description revisions), unit-tested; `feed.ts` (the panel's activity feed: history and comments merged, see "Activity history" below) and `threads.ts` (comment threads: replies by root, resolutions by seq, pending replies; see "Comment threads") with `threadReader.ts` (a long task's thread reads: comment pages first, then `list_thread`; a lazy chunk) and `activity.ts` (the board activity panel's `activity` paging, kind filter and live events), unit-tested; `attachments.ts` (one item's attachments by id with tombstones, sizes, the preview allowlist, removal and refusal wording; see "Attachments" below); `agents.ts` (`list_agents` for the pickers); `waiting.ts` (the "Waiting on you" feed: `find_items { waiting_on }`, its re-reads and board slugs); `members.ts` (`list_members` pages for the Members panel and the settings page, role changes by seq) and `statuses.ts` (the settings page's status sets of both kinds, by seq, with the optimistic reorder; see "Board settings"), unit-tested in `board.test.ts` |
| `crates/board-ui/web/src/navGuard.ts`, `views/prompts.ts` | the tab's draft registry (see "Unsaved drafts"), the confirmed-leave pass and the history positions App gives each entry; one lazy chunk for App's modal prompts: the switch question (`TokenSwitch.tsx`) and the unsaved-changes question (`UnsavedPrompt.tsx`) |
| `crates/board-ui/web/src/route.ts` | hash routes: `#/b/<slug>` (a board's task view), `#/b/<slug>/projects` (its project view), either followed by `/i/<number>` (that item's detail panel over the view), `#/b/<slug>/settings[/<section>]` (the board settings page, over the task view's key), `#/unified[/b/<slug>/i/<number>]` (the unified view), `#/waiting[/b/<slug>/i/<number>]` (the "Waiting on you" view and its selected item), anything else the board picker |
| `crates/board-ui/web/src/markdown.ts`, `markdownDom.ts` | the markdown parser (a tree, never HTML) and the DOM builder (`createElement`/`createTextNode` only); see "Markdown" below |
| `crates/board-ui/web/src/safeLinks.ts` (with `tokenEntities.ts`, generated), `tokenProjection.ts`, `copyRedaction.ts`, `views/TokenNote.tsx` | sign-in token redaction: `safeHref`, `redactText` and the one scanner's edits (entry); the editors' projection with its markers and note (lazy, with the editors); the page's copy and cut handler (entry); see "CSP and security constraints" |
| `crates/board-ui/web/src/mentions.ts`, `mentionOutcome.ts`, `mentionNotes.ts`, `mentionSuggest.ts`, `views/MentionField.tsx` | mention offsets (bytes to string indexes) and stale-span checks (entry, for rendering); the chip label and the "notes to show" check (item panel); the save notes (loaded on demand); autocomplete ranking and insertion (with the lazy list); the `@` autocomplete field; see "Mentions in the panel" |
| `crates/board-ui/web/src/relations.ts`, `views/Relations.tsx`, `views/boardSlugs.ts` | task relations (phase 16): the related-item decoders, `#12`/`board#12` parsing and naming; the panel's lazy Relations section; other boards' slugs for cross-board links (one `get_board` per board); see "Task relations" |
| `crates/board-ui/web/src/history.ts`, `diff.ts` | a history event described as rows of parts (status, label, agent and PR chips, related items, a description revision) from its `changes` display snapshots, with the pre-phase fallback; the small line diff for "description edited"; both unit-tested as plain text |
| `crates/board-ui/web/src/pullRequests.ts`, `filters.ts` | the client-side pull-request reference parser (the server's canonical form), the GitHub URL built from it, the PR filter; the board's card filters (label, project, PR, stale owner) and the activity sort; see "Pull-request references" and "Board filters and sort" below |
| `crates/board-ui/web/src/richText.ts`, `views/RichInput.tsx`, `views/richInputLazy.ts` | the rich comment input: the segment model (text and mention chips), serialization to `@handle`, parsing with the daemon's mention rules, the typeahead query, picking, pasting and deleting a chip whole, and a chip's status text, all pure and unit-tested; the contenteditable editor, a lazy chunk; see "Mentions in the panel" |
| `crates/board-ui/web/src/moveBoard.ts`, `views/MoveBoardDialog.tsx` | moving a task to another board (phase 17): the preview's rules (category mapping, labels by name, auto-joins and the member limit, the quota), pure and reached only from the dialog; the "Move to board…" dialog, a lazy chunk; see "Moving a task to another board" |
| `crates/board-ui/web/src/draftKey.ts` | one idempotency key per draft (`DraftKey`): reused for a retry of the same draft, fresh for a changed one or after a write; unit-tested |
| `crates/board-ui/web/src/styles.css`, `src/styles/` | the stylesheet: `tokens.css` (the color roles, the type, spacing, radius, motion and layer scales; DESIGN.md), the legacy layer and one file per surface, imported in cascade order (`scripts/split-styles.mjs` made the split) |
| `crates/board-ui/web/lint/` | the design lint, a dev-only package (stylelint, ESLint with typescript-eslint on TypeScript 6, the ratchet `baseline.json`, the disable allowlist); `build-ui.sh` runs it; see docs/design/lint.md |
| `crates/board-ui/web/src/ui/` | the shared primitives (DESIGN.md, `docs/design/primitives.md`): `Button`, `Menu` (`MenuList`, `Menu`, `MenuButton`), `Combobox`, `Select`, `Popover` with `place.ts`, `Chip`, `StatusGlyph` and `PriorityIcon`, `Badge`, `Count` and `Dot`, `TextField` and `TextArea`, `Notice`, `ConfirmDialog`, `Tooltip` (with the lazy `tooltipOverlay.tsx` loaded on first hover or keyboard focus), `Tabs`, and the shortcut registry (`shortcuts.ts`); each file imports its own CSS (token roles only), so only what the app uses is bundled; `catalogue/` is the headless catalogue page, built on its own (`vite.catalogue.config.ts`, never shipped) |
| `crates/board-ui/web/src/settings.ts` | per-viewer preferences in `localStorage` (`board.settings`), every access wrapped, defaults when unavailable |
| `crates/board-ui/web/src/views/` | Solid components (`Topbar` (the shared top bar's brand and its ⋯ "More actions" menu, the lazy `TopbarMoreMenu`; the bar's widths: docs/design/layout.md, "The top bar"), `BoardPicker`, `BoardView` with the Tasks/Projects toggle, filters, settings menu, join prompt, instructions panel and editor, lazy `DropMessage` dialog, `Column`, `Card`, `ItemPanel` (the item detail panel), `PullRequests` (PR chips, the panel's PR section, the header's Find PR), `Dependencies` (the panel's lazy dependency section), `ItemFields` (the panel's lazy free-form fields), `ItemActionsMenu` (the lazy More actions menu shared by item pages), `Waiting` (the header's "Waiting on you"), `WaitingShell` (the panel's light "Waiting on" section: the heading and "Ask…" of a task that waits on no one, part of the item panel's chunk) and `WaitingSection` (the full section: the wait, its quick reply, the question forms and the Ask form, a lazy chunk loaded when the task waits, when a form or reply draft of it was left open (`waitingState.ts`), or on "Ask…"; pointing at or focusing "Ask…" starts the load), `threadRoot` (a thread's feed entry: a root without replies as a light row with Reply and Resolve thread, the threads' view state, kept for the page's life with each reply draft, and `R`'s composer opening, part of the item panel's chunk) and `Threads` (the feed's comment thread cards and their composer, a lazy chunk loaded when a thread needs its card, with `threadExcerpt.ts`, the resolved line's redacted excerpt), `Activity` (history entry rows shared by the item panel and the board activity panel, and the lazy entry point of the revision diff), `Attachments` (the comment chips and the comment form's attach control, downloads and previews; the panel's section is the lazy `AttachmentsSection`), `Markdown`, `Inbox` with the header button and the inbox panel, `BoardSettings` with `SettingsCatalog` and `settingsKit` (the board settings page; see "Board settings")); `bridge.ts` turns store change notices into per-column, per-card, label-catalog and project-list signals; the lazily loaded panels are `ItemPanel` (with `TitleEditor`, `DescriptionEditor`, `AttachmentsSection`, the rich comment input `RichInput` and the `@` list `MentionMenu` inside it), `BoardActivity`, `RevisionDiff`, `WaitingList`, `Members`, `BoardSettings` and the Markdown renderer for board instructions (through `lazy.tsx`, see "Bundle budget"); `clock.ts` is the page's one minute clock (`minuteNow`, started on first read) and the owner-activity texts (`activeAgo`, `absoluteTime`) |
| `crates/board-ui/web/src/dnd/` | pointer, touch and keyboard drag-and-drop |
| `crates/board-ui/web/src/views/files/AttachmentTree.tsx`, `views/attachmentTree.ts`, `views/attachmentName.ts` | The lazy tree groups and searches files by `path ?? name` with `attachment.paths`. Tab labels use the leaf `name`. Blob downloads use the daemon's `Content-Disposition` filename. |
| `crates/board-ui/web/src/store/attachmentPreview.ts` | Only the lazy preview loads the JSON formatter, content type checks, size limits and tab navigation helper. |
| `crates/board-ui/web/src/views/ListView.tsx` | Lazy board and Unified lists share `GroupedList`. In a single-board List, `Shift+J` and `Shift+K` focus the first row of the next or previous nonempty, expanded group. `GroupedRows` also serves the project page. |
| `crates/board-ui/web/src/views/BoardActivity.tsx`, `ActivityFilters.tsx` | One lazy drawer serves board Activity and My Activity. My Activity sends `all_boards: true` and `source: "me"`. The pickers send IDs in `boards` and `projects`. Without `activity.filters`, the UI hides My Activity and sends no personal request. |
| `crates/board-ui/web/public/` | the icons, copied as is into `dist/`: `favicon.ico` (16, 32 and 48 px PNG frames), `favicon-32x32.png`, `apple-touch-icon.png` (180 px); see "Icons" under "Bundle budget" |
| `crates/board-ui/build.rs` | embeds `web/dist` (or a fallback page) into the binary |
| `e2e/` | Playwright tests against a real `boardd` on a temporary `BOARD_HOME`; `rpc.ts` calls it as the local administrator (Unix socket) or as an agent (TCP) |

## Navigation

`Navigation.tsx` keeps one shell per session. Follow the
[navigation state model](../design/views.md#navigation-state-model).
On desktop, reserve the saved rail width before the first paint. Show the
landmark, fixed links and footer at once. On a phone, keep one opener in
the shell while the view loads and after its top bar appears. Only the
board tree waits. Show its loading or Retry line inside the rail.
On a direct item link, request the tree as soon as the item or an error appears.
Do not wait for a timer, an idle period or user input. On a phone, load
the board list when the drawer opens. Keep it mounted across routes.
`left-nav.spec.ts` checks for zero layout shift and reuse of the rail.

## Commands

```bash
scripts/build-ui.sh                 # npm ci, typecheck, design lint, unit tests, vite build, budget check,
                                    # and the primitives' catalogue (dist-catalogue/, never shipped)
cargo build -p boardd               # embeds the freshly built web/dist
(cd e2e && npm ci && npx playwright install chromium && npx playwright test)
(cd crates/board-ui/web && npx vite build --config vite.catalogue.config.ts)   # the catalogue alone
scripts/ui-screenshots.sh "$PWD/target/ui-shots"   # board.png (task view), board-live-update.png,
    # board-after-drag.png, board-label-filter.png, board-instructions.png,
    # board-projects.png, board-join.png, board-dark.png, board-projects-dark.png,
    # inbox-badge.png, inbox-panel.png, inbox-message.png, inbox-panel-dark.png,
    # inbox-message-dark.png, item-detail.png, item-detail-history.png,
    # item-pickers.png, item-steal-confirm.png, item-description-edit.png, settings-menu.png,
    # drop-message.png, instructions-rendered.png, instructions-editor.png,
    # item-detail-dark.png, instructions-editor-dark.png, board-settings.png,
    # board-settings-statuses.png, board-settings-dark.png, board-prs.png,
    # board-pr-filter.png, item-prs.png, item-detail-prs.png, find-pr.png
    # and the same five with -dark, item-activity.png, item-activity-diff.png,
    # board-activity.png, board-activity-handoff.png, item-activity-dark.png,
    # board-activity-dark.png, board-blocked.png, item-dependencies.png,
    # board-blocked-dark.png, item-dependencies-dark.png,
    # item-cross-board-deps.png, item-cross-board-deps-dark.png,
    # item-subscription-level.png, item-subscription-level-dark.png,
    # waiting-on-you.png, item-waiting.png, waiting-on-you-dark.png,
    # item-waiting-dark.png, waiting-view.png, waiting-view-dark.png,
    # waiting-view-narrow.png, waiting-view-narrow-item.png,
    # item-attachments.png, item-comment-files.png,
    # item-attachments-dark.png, item-comment-files-dark.png,
    # item-attachment-preview.png and item-attachment-preview-dark.png,
    # item-comment-mention-menu.png, item-comment-mention.png, both with -dark,
    # ui-catalogue.png, ui-menu.png, ui-confirm.png and the same three with -dark,
    # ui-focus-<variant>.png (each button variant focused), each with -dark;
    # the run fails if any catalogue control Tab reaches shows no focus ring
```

Inside `crates/board-ui/web`: `npx tsc --noEmit -p tsconfig.json`,
`npx vitest run` (store, client, session and SSE unit tests, no browser),
`npx vite build`.
The e2e needs `boardd`, found through `BOARDD_BIN` (default
`target/debug/boardd`; point it at your own `CARGO_TARGET_DIR` in a shared
worktree), and the catalogue that `scripts/build-ui.sh` builds: the kit's
contract spec (`e2e/tests/ui-kit.spec.ts`: an async source never picks a
stale row, focus after a dialog opened from a menu row, a ConfirmDialog in
a popover) runs on it. It does not use the `board` CLI:

- every spec imports `test` and `expect` from `e2e/backstop.ts`: an auto
  fixture that fails a test whose pages ever showed a board-format token
  (see "CSP and security constraints", the token backstop); at teardown it
  lets route handlers still in flight end quietly (`quietRoutes`: closing a
  context disposes their fetched responses), and a test that closes a
  routed context of its own calls `quietRoutes` first;
- global setup registers the human agent `e2e-human` as the local
  administrator (`register_agent` over `$BOARD_HOME/run/boardd.sock`, no
  token) and seeds the `e2e` board over RPC with that agent's token
  (`SEED` in `rpc.ts`: instructions, a label group and colored labels, two
  projects, tasks with owners, subscribers and a project). Tests only read it;
  a test that writes creates its own board (`createBoard`, whose creator is
  a member);
- inbox tests sign in as their own fresh human (`newAgent(state, …, "human")`
  and `authorize(page, state, it)`), so the badge counts only what the test
  sends it;
- tests that need a second actor register one (`newAgent` in `helpers.ts`),
  join the board with it (`joinBoard`: changing a board needs membership)
  and act over RPC with its token;
- teardown sends `shutdown` over the socket.

**Required for UI PRs (P2 surface PRs, any change under
`src/ui/` or to a surface's look):** run `scripts/ui-screenshots.sh`, attach
the light and dark shots of the surfaces you changed, and say in the PR that
it passed. It is the focus-ring audit (every control Tab reaches in the
catalogue shows a ring) and the only visual check: CI runs the e2e
(`tests/**`), never `e2e/screenshots/shots.spec.ts`.

Tokens stay in memory or in the 0600 `e2e-state.json` inside the temporary
home; never print one or put it in a URL, an assertion or a trace. Set
`KEEP_BOARD_HOME=1` to keep the e2e daemon's temporary home (its
`boardd.log`) for debugging.

The Rust build never needs Node: without `web/dist/index.html` the binary
embeds a fallback page that says to run `scripts/build-ui.sh`.
`BOARD_UI_DIST=<dir>` makes `build.rs` embed another directory (tests).

## Left navigation

`Navigation.tsx` renders the fixed links, footer and phone opener. The
board tree loads separately in `LeftNav.tsx`. The rail and phone drawer
share the [local icons](../design/icons.md#left-navigation).

The Boards heading toggles the list. Each board row toggles its own links.
Click anywhere on either row, or press Enter or Space when it has focus.
The triangle follows the label, including on the Waiting on me quick view.
The indented Tasks link opens the board.

The tree reads the viewer's saved order on open when the server offers
`board.order.v1`. It starts in slug order and appends unranked boards.
Use drag, the row menu, or Alt+Up and Alt+Down to move a board and its links.

## Bundle budget

`scripts/check-ui-budget.sh` (run by `build-ui.sh` and CI) measures every
file gzipped at level 9 by Node's zlib (`scripts/ui-size.mjs`), the same
compressor on a Mac and on CI, so the same bundle measures the same
everywhere; it fails above a checked limit:

- **First load ≤ 80 KB** (`UI_BUDGET_KB`; the maintainers' cap, which only the
  owner changes): the entry script and stylesheet
  `dist/index.html` references, plus every file it preloads
  (`<link rel="modulepreload">`/`preload`). This is what a page pays before
  it can show a board.
- **Task content at most 170,798 B**: what a typical task open loads (the first load,
  the board view, the task panel, its lazy sections and the comment box). It
  is measured, never listed: Playwright opens a task with a
  description, a comment, an attachment and a relation, gzips every script
  and stylesheet through the point when the sections and rail appear
  and asset requests stop for two frames. It runs with a default and a
  configured board icon and reports content, shell, drawings and sum
  (`e2e/tests/item-detail.spec.ts`).
  Navigation belongs to the app shell because every view shares it. A task
  opened from a list reuses it. Give only `LeftNav.js`, `LeftNav.css`,
  `BoardPicker.js`, `BoardPicker.css` and `Divider.js` a separate combined
  cap of 9,035 B (8,935 B measured plus 100 B of room). Ignore only the
  build hash in each name. Give only `entityDrawings.js` a separate 3,393 B
  cap (3,293 B measured plus 100 B of room, at most 4,000 B). Require the
  configured icon to load that chunk and the default icon to skip it.
  Count all other files against the 170,798 B
  content cap (170,698 B measured, plus 100 B of room).
  This includes the drag code that the board requests on mount.
  The script also prints the task panel's static
  closure (the first load plus `src/views/ItemPanel.tsx` and every chunk and
  stylesheet it imports statically, from Vite's module graph:
  `dist/.vite/manifest.json`, `scripts/ui-graph.mjs`) and its full reach
  (with every lazy section, editor and dialog), not checked.
  `scripts/build-ui.sh` moves the manifest out of `dist/` into
  `dist-manifest/` once checked: it is neither embedded nor served.

The first load, task content, navigation shell and drawings have separate limits.
Two growth guards follow:

- **Each lazy chunk ≤ 40,960 B** (`UI_CHUNK_BUDGET_KB`): every JS or CSS file
  `index.html` doesn't reference, so no one surface grows too big.
  The drawing chunk also keeps its 3,393 B cap and counts in the total.
- **Total at most 409,947 B** (about 400.3 KB) covers all JS and CSS in
  `dist/`, lazy chunks included. `UI_TOTAL_BUDGET_KB` overrides it in whole
  KB. Lazy chunks are also listed on their own.
  The cap is 405,482 B measured, plus 2,417 B for the status menu on list rows,
  plus 2 KB of room. A feature change does not
  move it: when the room is used up, it moves in its own pull request.
  It is only a growth alarm, not a measure of what a user loads: it counts
  code that no session loads at once, and the overhead of splitting (each
  chunk compresses alone and carries import glue: the same code as one
  bundle measured 205,674 B against 230,954 B split on 2026-11-15).
  The first-load trim measured 394,845 B total and 167,734 B task content,
  with 100 B of room in the cap.
  Hiding empty list sections measured 392,556 B total against main's
  392,144 B, with 100 B of room in the cap.
  The filter page-error change measured 392,159 B total against main's
  392,063 B.
  The item panel split measured 392,063 B total and 168,259 B task
  content. Main measured 392,208 B total and 168,149 B task content
  before the split.
  The sidebar builds before and after the appearance merge measured
  384,275 B and 389,523 B total, with 166,877 B and 167,272 B task content.
  The lists, inbox and search board marks build measured 391,968 B total,
  with 100 B of room in the cap. Its stacked base measured 390,986 B total
  and 167,952 B task content after main's composition-Escape change.
  Main's sign-in link check measured 387,550 B total and 167,400 B task
  content. The bounded board check measured 387,342 B total, following the board
  appearance build (386,480 B) and the
  one-client board check build (381,375 B,
  with 166,567 B task content), main's hosted inbox and board check build
  (381,285 B, with 166,210 B task content), main's first-load trim build
  (380,609 B, +149 B split overhead), and hosted inbox recovery (380,460 B
  and 167,053 B task content). The earlier access-end signal build
  measured 380,082 B total and 166,775 B for task content. The shared right
  column measured 379,945 B. The board identity build measured 376,698 B and
  used a cap of 376,798 B. Before board identity, main measured 371,832 B.
  Earlier caps used 371,867 B with multiple waits and 370,395 B with deferred
  drag and the move-message dialog, with 100 B of room in each.
  The cap before it (369,202 B) used 368,528 B, plus 574 B for the
  navigation icons, plus 100 B of room. The previous cap (368,615 B) used
  main's measured total (364,381 B), plus 4,134 B for the CSV preview,
  plus 100 B of room. The cap before it (365,460 B) was main's
  measured total (364,699 B), plus 661 B for navigation on every page,
  plus 100 B of room. The cap before it was 364,813 B.
  The cap before it (357,865 B) was main's measured total with the board settings changes
  (356,032 B), plus 1,733 B for the non-member view changes, plus 100 B of room
  (main's cap was 356,132 B). An earlier cap was main's CI-measured total after the description editor font
  change (311,610 B), plus 1,106 B for the board view changes (312,716 B),
  plus 100 B of room. The cap before it (311,674 B) was main's CI-measured
  total after the Task Activity focus change (311,450 B), plus 124 B for the
  Jump to newest slot, plus 100 B of room. The one before that (311,631 B) was
  main's
  CI-measured total after Quick open boards (311,370 B), plus 161 B for the
  Unified View page bound, plus 100 B of room. The one before that
  (311,470 B) was main's CI-measured total after the sub-task
  breadcrumb change (310,491 B), plus 879 B for the Boards group in Quick
  open, plus 100 B of room. The one before that (310,591 B) was main's
  CI-measured total after the
  theme token change
  (310,352 B), plus 139 B for the parent link in the sub-task breadcrumb, plus
  100 B of room. The one before that (310,452 B) was main's CI-measured total
  after the hosted board grant
  recovery (310,317 B), plus 35 B for the theme token contrast change, plus
  100 B of room. The one before that (310,417 B) was main's CI-measured total
  after the hosted event and history
  follow-ups (308,880 B), plus 1,437 B for hosted board grant recovery in
  multi-board views, plus 100 B of room. The one before that (308,980 B) was
  main's total after the Jump to newest control (308,122 B), plus 758 B for
  the hosted event and history follow-ups, plus 100 B of room. The one before
  that (308,222 B) was main's total after the hosted unavailable states
  (307,417 B), plus 705 B for the Jump to newest control, plus 100 B of room.
  The one before that (307,517 B) was main's
  total (305,297 B), plus the CI-measured increase for hosted unavailable
  states (2,120 B), plus 100 B of room. The one before that (305,397 B) was 305,046 B, plus 251 B for the
  picker cancel, plus 100 B of room. The cap before that (305,146 B) was
  main's total after the wait marks (305,095 B), minus 49 B
  that the caret fix saves, plus 100 B of room. The one before that (305,195 B)
  was 303,177 B, plus 1,918 B for the wait marks, plus 100 B of room. The cap
  before that (303,277 B) allowed 315 B above the cap before that (302,862 B),
  plus 100 B of room. That one used the 2026-12-11 main measurement
  (294,429 B), plus the measured increase of the "Waiting on you" view
  (8,333 B), plus 100 B of room. Before it, the UI
  budget plan (agreed by the orchestrator 2026-11-15) set it to 288 KB in
  one step for Linear Visual Parity's phases 2 and 3, with
  main at 231,132 B (first load 69,487 B, a typical task open 154,751 B).
  A trim pass found no saving that keeps every surface's load: no module is
  in two chunks, and merging the shared lazy chunks (Markdown, the menu
  kit, mentions, the mention field) made the inbox, the create form, board
  settings or the palette load 19 to 36 KB more, since no two of them have
  the same importers; so `vite.config.ts` merges none. It
  is measured again before phase 4, and each raise follows the cap rule
  below. Earlier: the owner set 144 KB on 2026-11-13 (from 120 KB); the
  lead then raised it to 160, 168, 184, 192, 208 and 240 KB as features
  landed. The first load is the limit to watch: the
  entry trim took it from 77,218 B to 69,564 B on main at
  a3815df (see "Entry trim" below), and lazy-loading the Markdown renderer
  (PR #90) took it down to 63,877 B on main at 9b42151. The
  design lint and its ratchet are never traded for budget.

**Setting the total cap** (orchestrator, 2026-12-12). A PR sets the total cap to
main's CI-measured total when the PR is queued, plus the PR's own
CI-measured increase, plus 100 B of room. It does so in its own small
commit after it merges main, in the three places that carry the number:
`scripts/check-ui-budget.sh`, `docs/ARCHITECTURE.md` and this guide. Post the
three numbers on the task. Use the CI numbers, not a local build. Ask the
orchestrator first only when the PR's own increase is over 1,500 B or when
the PR changes the first-load or the largest-lazy-chunk cap.

**Icons** (`web/public/`, linked from `index.html`) are separate requests
that the browser makes after the page, so the budget, which counts JS and
CSS only, doesn't include them. They add 19,639 B to `dist/` and to the
`boardd` binary:

- `favicon.ico`: 5,350 B;
- `favicon-32x32.png`: 1,652 B;
- `apple-touch-icon.png`: 12,637 B.

`boardd` serves them at the root with `image/x-icon` and `image/png` and
`Cache-Control: no-cache`, plus an ETag. The CSP's `default-src 'self'` and
`img-src 'self'` allow them. There is no web manifest, so there are no 192
or 512 px web icons. The web icons use the same art as
`docs/assets/fleet-board.png`. They crop to the art and use a thin, equal
transparent margin on all sides. The README logo keeps a wider margin.
`scripts/make-favicons.sh` generates the previous icons. Do not use it to
replace the current icons.

**Rarely opened panels load lazily** (`views/lazy.tsx`, `lazyPanel`: a
dynamic `import()` on first render, a small "Loading …" placeholder
(`lazy-loading`), and on failure an inline error whose Retry
(`lazy-error`, `lazy-retry`) calls the factory again for a fresh `import()`,
which headless Chromium really refetches; once a retry has failed too, the
error also offers Reload (`lazy-reload`, `location.reload()`), because a tab
left open across a boardd upgrade asks for chunk names the new build no
longer serves). Today: **the item panel** (`ItemPanel.tsx` with
`store/itemController.ts`, `store/item.ts`, `store/feed.ts`, its fields,
the light "Waiting on" section (`WaitingShell.tsx`; the
full `WaitingSection.tsx` is a chunk of its own, loaded when the task waits
or on "Ask…"), the right column's lazy sections for dependencies, relations,
pull requests, fields and links (loaded for populated sections or when the
viewer opens an add form through More actions), the lazy `ItemActionsMenu`
and attachment controls; loaded the first time a card or an
item link opens, so first paint is the board alone: its cards, counts,
pull-request chips, attachment counts, presence dots and the "Waiting on
you" count stay in the entry, and the manifest checks the board view needs
live in `features.ts` so that importing one never pulls a panel in), the
unified view (`UnifiedView.tsx` with `store/unified.ts`, loaded on
`#/unified`; the switcher's entry, the route and the card's board chip and
status note stay in the entry), the
create form (`CreateItemForm.tsx`, loaded on "New task"/"New project", a
column's "+" or `c`; the buttons and shortcut stay in the entry, and the
form loads `createItem` from `store/boardWrites.ts`), the
board activity panel
(`BoardActivity.tsx` with `store/activity.ts`), the description revision
diff (`RevisionDiff.tsx` with `diff.ts`), the "Waiting on you" list
(`WaitingList.tsx`; the header button, its count and the feed stay in the
entry), the "Waiting on you" view (`WaitingView.tsx` with
`store/triage.ts` and `waiting-view.css`, loaded on `#/waiting`; it mounts
the item panel's chunk in its `pane` layout keyed by the item, its board and
its store generation, reads the newest 500 waits in `WaitingPages`
(`query_items`, `waiting:@me`, `waiting_desc`, tasks and projects), and
updates the list without unmounting or replacing the open pane on stream
events, resets or external changes—a reset keeps the last rows, and there is
no automatic advance after an external change, so an item whose wait ends
elsewhere or that is deleted stays open with its note, while the viewer's
own answer, reply, comment or Clear advances to the next visible row only
on proof from the item's history that it ended that exact wait, once its
writes and uploads settle and a list read that started after them lands.
For rows that leave the list, the view runs up to eight item history reads at
a time, shared with the proof of the viewer's own write, and queues the rest,
including boards whose panels never opened. A newer clear event
with the row's wait ID supplies its mark. The viewer's event shows
"Answered" and another actor's event shows "Cleared". A failed history read
drops the row. Refresh or a stream reset drops marks on the next successful
read that started after it. During an inbox reset before a paged
read has completed, the list drops its feed fallback and shows its loading
state until a post-reset paged read lands (pre-reset feed reads never publish).
The route and the header's split entry stay in the entry, and the feed keeps one page), the Members panel (`Members.tsx` with `store/members.ts`; the
presence dots and cache stay in the entry), the board settings page
(`BoardSettings.tsx` with `SettingsCatalog.tsx`, `settingsKit.tsx` and
`store/statuses.ts`, loaded on the header's gear or a settings address;
the gear and the route stay in the entry, and it loads `Members` alongside
for the member rows), how to sign in
(`SignInHelp.tsx`, opened by the "Not signed in" chip, which stays in the
entry), the modal prompts chunk (`prompts.ts`: the switch question
`TokenSwitch.tsx` and the unsaved-changes question `UnsavedPrompt.tsx`,
fetched when a `#token=` link is first checked or a draft first blocks a
move; stripping, the history lifecycle, the adoption rule, the
generation and the draft registry stay in the entry, and nothing is
adopted while the chunk loads; see "CSP and security constraints"), the
move-message dialog (`DropMessage.tsx`, loaded on its own when a drop asks
for a message), the
tooltip overlay (`ui/tooltipOverlay.tsx` with `place.ts` and
`tooltip.css`, loaded by `Tooltip.tsx` on the first hover or keyboard
focus intent while `aria-describedby` stays in the entry), the `@` mention autocomplete
(`MentionMenu.tsx` with `mentionSuggest.ts`, loaded on the first `@`; until
it loads, or if it can't, the field is a plain input and typing works; it
does not offer a handle shaped like a sign-in token, which a pick would
write whole into the plain field's value: the comment box mentions it as
a chip, PR #106 re-check;
mention rendering stays in the entry, since it shows wherever comments do),
and, inside the item panel, chunks of their own: its inline title editor
(`TitleEditor.tsx`, loaded on Rename), its description editor
(`DescriptionEditor.tsx`, loaded on Edit), the mention notes after a
save (`mentionNotes.ts`, imported by those editors and by the comment box
only when a save reports unresolved or unsubscribed names),
the Attachments section (`AttachmentsSection.tsx`: the list,
upload by picker and drop, download, removal; the comment chips and the
comment form's attach control are in `Attachments.tsx`, part of the item
panel), the attachment preview (`AttachmentPreview.tsx`, loaded the first
time one opens), the comment thread card (`Threads.tsx` with `threads.css`,
loaded when a thread has replies or a resolution, a reply is sending or
its composer opens; until then a root is a light row, `threadRoot.tsx`, see
"Comment threads"), the thread reader (`store/threadReader.ts`, loaded
only when a shown root's replies are not all held: a long task), and the Relations section (`Relations.tsx`: the relation lists,
relate and unrelate, "Mark as duplicate of…"; the relation reconciliation
is in `store/item.ts`, and the card's "Duplicate of" chip in the entry). Board instructions load the Markdown renderer lazily
(`Markdown`, a 6.4 KB chunk): the join prompt shows them a moment after
first paint, and the link-safety rules plain-text surfaces need stay in the
entry (`safeLinks.ts`). **A new panel that
most sessions never open should be lazy too.** Keep `lazyPanel`'s render
free of `Dynamic` and props spreads: they pull more of the Solid runtime
into the entry than such a panel weighs.

Build shape (`vite.config.ts`): one entry chunk for everything loaded at
start (a `codeSplitting` group over the `$initial` modules; without it the
bundler splits the Solid runtime and the API client shared with the lazy
chunks into a third chunk that `index.html` modulepreloads, which costs
the first load more than the lazy panels save), one chunk per lazy panel
importing from the entry, and a static `itemState` chunk for the item
controller, store and thread state that preloads with the item panel.
Seven-character base-36 hashes keep the entry's preload table within
the first-load budget. A shared lazy chunk for what the item panel and
the board activity panel both use (`Activity`: the history rows and
`history.ts`) loads alongside whichever opens first. The build uses
`modulePreload: { polyfill: false }` and per-chunk CSS (`cssCodeSplit:
true`): the entry stylesheet carries what the first screen draws (the
`styles.css` index and the entry's kit rules), and each lazy chunk brings
the stylesheets its modules import. The lazy panels' surface rules split
across two shared style modules so each surface loads only its own CSS:
`views/panelStyles.ts` carries `activity.css`, `attachments.css`,
`markdown.css`, `mentions.css`, `item-prs.css`, and `item-detail.css`
(including the relation-form rules) for the item panel, board activity,
markdown, and mention editors; rare menu and panel line icons live in
`ui/panelIcons.tsx` or their sole lazy view.
`views/sidePanelStyles.ts` carries `inbox-panel.css` and `create-form.css`
for `InboxPanel.tsx` and `CreateItemForm.tsx`. `BoardSettings.tsx` imports
`board-settings-page.css` directly. These styles stay out of the task
panel load. Vite's preload fetches a chunk's CSS with its JS and waits
for it, so a panel never renders unstyled; the CSS is a same-origin `<link>`
under `default-src 'self'`. The Find PR menu's rules load with it
(`find-pr-menu.css`, imported by `FindPrMenu.tsx`), and the board empty-filter
summary (`NoMatches.tsx`) loads lazily via `lazyPanel`. A lazy panel that
draws these surfaces imports the styles it uses (the "lazy panels" smoke
in `board.spec.ts` checks that the styles arrive).
Vite remembers failed stylesheet links as loaded. The build replaces its
preload helper (`vite.config.ts`, `src/lazyStyles.ts`) but keeps Vite's
dependency list for each import. Preload the scripts and wait only for the
stylesheets in that list. Share each in-flight request. Remove a failed
link and its cache entry so Retry requests it again. A failed board tree
stylesheet must not block an item editor, or the reverse. Check the helper
module ID and the root-relative asset paths when upgrading Vite.
Only lint-clean rules move between stylesheets
(the ratchet counts per file). `dist/index.html` references only the entry
script and the entry stylesheet: nothing is preloaded, and the lazy chunks
are never preloaded.

The task panel loads `attachments.css` for the file list, chips and Attach button.
Only `AttachmentTree.tsx` imports `attachment-tree.css`. A task with one flat
file needs neither the tree nor the preview to show the attachment section.
Only `AttachmentPreview.tsx` imports `attachment-preview.css`. The split,
tab bar and viewer styles load when the first file opens; the task keeps only
the click bridge and the empty preview slot on its usual path.

Figures (`scripts/build-ui.sh`, Node's zlib at level 9, main after the
board settings gate fixes, plus the primitives kit): first
load **66,543 B** (entry 56,270 B + CSS 10,273 B), 15,377 B under the
budget. That is +1,836 B over main's 64,707 B before the kit: the shortcut
registry and Solid's `Portal` in the entry, and the menu, popover and
button rules in the one stylesheet, less the old Board filter rules. The
kit itself is tree-shaken: only what the app uses ships (today the Board
filter's `Menu` and `Popover`, in `UnifiedView`). Lazy chunks: `Activity`
7,349 B, `AttachmentsSection` 2,387 B, `BoardActivity` 3,555 B,
`BoardSettings` 14,103 B, `CreateItemForm` 2,753 B, `DescriptionEditor`
1,149 B, `ItemPanel` 24,210 B (with cross-board dependencies: the board
select, the "Blocks" list and the 30 s re-read of cross-board rows),
`Members` 2,319 B (with `store/members.ts`, shared with the settings page),
`MentionField` 527 B (shared by the panel and the form), `MentionMenu`
1,472 B, `mentionNotes` 500 B, `mentionSuggest` 624 B (shared by
`MentionMenu` and `RichInput`), `Relations` 3,784 B, `RevisionDiff` 1,782 B,
`RichInput` 6,538 B, `SignInHelp` 507 B, `TitleEditor` 1,201 B,
`UnifiedView` 14,011 B (+4.6 KB: the Menu core; it also resolves former
slugs) and `WaitingList` 853 B (89,624 B). With the omni-search
(measured on main after the entry trim, #94, at `9b42151`):
first load **73,539 B** (+3,899 B over 69,640 B: the search field with the
kit's `IconButton`, its tooltip and the field and button rules, which the
entry trim had left lazy; the views' shared search wiring
(`search/viewSearch.tsx`), the `/` and `⌘K` shortcuts, the `?q=` route
helpers and the matcher's load-failure notice; the matcher itself is lazy,
and its import used `withStyles`). The fuzzy matcher
and card matching are the lazy `cards` chunk, shared by the palette and by
`filter`, which the views load on the first query; `Palette` and `Menu` are
lazy too. Total **192,513 B** (+6,145 B over 186,368 B; cap 192 KB =
196,608 B, #99: 4,095 B left; the palette's rules are its own
lazy stylesheet). Before it: total **156,167 B** (cap 160 KB =
163,840 B, raised by the maintainers when cross-board dependencies met 144 KB:
7,673 B left). Opening the first task loads `ItemPanel`, `MentionField`,
`Activity`, `Relations`, `RichInput` and `mentionSuggest` together, about
43.0 KB; the first "New task" loads `CreateItemForm` and `MentionField`,
about 3.3 KB; the unified view loads `UnifiedView`, 14.0 KB; the settings
page loads `BoardSettings` and `Members`, about 16.4 KB. (Figures before
2026-11-13 were measured with the system gzip, which read about 155 B more
on a Mac than on CI.)
With moving a task to another board on top (the departure
and arrival rules in the board store, the feature's props and the route's
`movedRoute` in the entry; the "Move to board…" dialog and its preview
rules a lazy chunk, `MoveBoardDialog`, loaded the first time the dialog
opens, 6,607 B, built from the kit's Select, TextArea, Notice and Button,
whose Menu and Popover now sit in a shared lazy `Menu` chunk, 5,576 B, that
the unified view loads too). Measured on main at 0db1a4a: first load
**70,959 B** (about +1,000 B over main: the entry's move rules plus the kit's field, notice, select and
dialog rules in the one stylesheet), `ItemPanel` 25,567 B; lazy chunks 103,735 B; total
**174,694 B**. On main at 7da3239 (with #86 and #62): `MoveBoardDialog`
6,578 B, `Menu` 5,985 B, `ItemPanel` 25,721 B; first load **77,529 B**
(main about 74.5 KB, so the move adds about 1.2 KB); lazy chunks 104,271 B;
total **181,800 B** (cap 184 KB: 6,616 B
left).

With token redaction beyond Markdown (measured against main
at 7b4c007): first load 68,060 B -> **68,283 B** (+223 B: the page's copy
handler, the wrapped-token pattern and the plain-text redactions in the
entry's views); the editing projection and its note are one lazy chunk the
editors share, `TokenNote`, 616 B; total 197,539 B -> **199,758 B** (cap
208 KB = 212,992 B: 13,234 B left).

**Entry trim** (the maintainers' first-load question; measured
step by step on main at 3c137c4, first load **77,529 B**):

| Step | First load | Change | Total |
|---|---|---|---|
| main | 77,529 B | | 181,800 B |
| 1. Lazy instructions panel (the Markdown stack) | | done in the entry-trim work: 71,143 B on its own | |
| 2. Lazy Inbox panel and Find PR menu (`InboxPanel`, `FindPrMenu`; the buttons, badge and counts stay; the item panel's PR section moves to `PullRequestsSection`; what waits on you was already lazy) | 72,734 B | -4,795 B | 183,963 B |
| 3. Per-chunk CSS for the lazy panels (`cssCodeSplit`, `panelStyles`): entry CSS 12,065 B -> 8,835 B | **69,572 B** | -3,162 B | 186,864 B (splitting repeats some gzip context) |

On main at a3815df (after the item panel's P2b restyle, #92): first load
77,218 B -> **69,564 B** (-7,654 B; entry CSS 11,805 B -> 8,664 B), total
181,275 B -> 186,681 B (cap 184 KB: 1,735 B left), with the lazy
stylesheet's Retry and Find PR's Esc fix (review run 1).

New lazy chunks: `InboxPanel` 2,402 B, `FindPrMenu` 1,644 B and the
`panelStyles` stylesheet 2,916 B; the kit's own stylesheets (`button`,
`Menu`, `MoveBoardDialog`) now load with their chunks too.

The task page and the Space peek (measured against
main at 48dd10f): first load 68,051 B -> **68,665 B** (+614 B: the open
intent in the entry, `views/itemOpener.ts`, which tells a click from `Space`,
makes the view inert under the page and hands the page the view's order; the
keys, the pointer and the focus's return load right after the view mounts,
`views/itemOpenerKeys.ts`, 611 B); total 220,067 B -> **225,287 B** (+5.2 KB,
under the 240 KB cap of #108). The page itself is lazy: its header
(`views/TaskPage.tsx`) and stylesheet (`styles/task-page.css`, about 800 B)
ride in the `ItemPanel` chunk (+2.6 KB).

The compact gutter (as Linear's sidebar): Pull requests,
Dependencies and Relations show their add form from a button in the section
heading (`pr-open` "Add PR", `dep-open` "Add", `relate-open` "Relate…";
`views/addForm.ts`), as Fields and Links already did. The button puts the
focus in the input; the form stays open after an add; Escape in the form
(after a result list's own Escape) hides it, gives the focus back to the
button and never closes the panel. Empty sections take one line: the "No
pull requests.", "No dependencies.", "No fields." and "No links." lines are
gone. A subscriber chip wraps inside its cell, its dot and name as one unit
(`subscriber-name`; `task-page.css`, in the panel's chunk). First load
68,665 B -> 68,659 B: bind `addForm`'s `onKeyDown` with an inline arrow (a
bare reference pulls Solid's `addEventListener` helper into the entry), and
the panel makes the Relations section's `addForm` (an import in that chunk
would tie it to the panel's chunk).

The Sub-tasks block: `views/SubTasks.tsx` and
`styles/sub-tasks.css` are a lazy chunk (about 4.2 KB of JS and 0.5 KB of
CSS gzipped). The panel loads it only for a task with sub-tasks (its
`child_count`, then `item_counters` by seq) or once the user starts to add
one; otherwise the panel's own chunk shows a light "Sub-tasks / Add
sub-task" row, so a typical task open (#133's check) fetches nothing more.
The header's done/total and ring come from the parent's counters
(`child_count`, `open_child_count`), never from the rows read; without
`item.open_child_count` it shows only the number of sub-tasks. Rows come from `list_items
{ parent }` (at most 5 pages of 100) and are read again 120 ms after any
event about the parent's `item_counters` or one of its children, so the
ring follows other sessions. A row's pickers use a target of the block's
own (`move_item` for status, `update_item` and `set_owner` with
`if_version` for the rest). In the first load only the card's `done/total`
chip and the board store's `open_child_count` counter (applied by seq, like
`child_count`; absent from daemons without `item.open_child_count`, never
read as 0) are new. "Hide done" is `hideDoneSubtasks` in `settings.ts`.

The #33 audit fixes for the item panel, measured
against main at 218f9ef: first load 69,301 B -> **69,078 B** (-223 B).
Most of `item-panel.css` styled only lazy surfaces (the panel, the create
form, settings) yet sat in the first load: those rules are now
`styles/item-detail.css`, loaded through `views/panelStyles.ts`. Only the
editor, conflict and feed-list rules that first-load views use stay in
`item-panel.css`. A computed-style dump of the page, the peek, the board,
the create form and settings (523 elements) was the same before and after
the move. That saving pays for the kit fixes in the first load: a disabled
button's shortcut hint dims, key hints are sans, a `Button` takes an
`aria-label`, and a combobox's list (`Popover`'s `matchAnchor`) is at least
its field's width and stays under it (shorter, scrolling) while 120 px fit.

Comment threads (measured against main at
8602610f, with the server half #117, the budget guards #133, the
ActorTag #141 and the ItemPanel split #137): the thread card is a lazy
chunk of its own, `Threads` (3,271 B), because in the panel's chunk it put
`ItemPanel` over the 40 KB per-chunk cap (42,771 B before the split). A
root without replies is a light row in the panel's chunk (`threadRoot.tsx`,
with `thread-root.css`); the thread store is a shared chunk of the panel
and the card (`threads`, 962 B). `ItemPanel` 36,351 B -> **38,690 B**;
first load 69,391 B -> **69,418 B**; total 238,240 B -> **245,571 B**; the
typical task open (the e2e case, which does not load the card)
**159,370 B** (cap at the time: 163,840 B).

ItemPanel headroom (measured against main at cc35d641):
the Dependencies and Fields sections are lazy chunks behind light shells
in the panel's chunk (`DependenciesShell.tsx`, `ItemFieldsShell.tsx`,
`lazySection.ts`). This makes room under the 40 KB per-chunk cap for the
next panel features. A typical open shows both sections empty and does not
load them. `ItemPanel` 39,780 B -> **35,488 B**. New chunks: `Dependencies`
2,631 B, `ItemFields` 2,325 B and `capped` 2,291 B (the item picker, the
combobox and `capped.tsx`, shared by Relations and Dependencies). Relations
loads `capped` on a typical open, and `TokenNote` now loads with the Fields
section only. The shell then imported the menu kit (`ui/Menu`) only for
the chunk graph (until the lazy due picker below). Without it, the bundler
splits `Popover` out of the `Menu` chunk, and each preload list in the
entry names one more file (+35 B on the first load). First load 69,581 B -> 69,585 B: the difference comes
from the hashed chunk names in the entry's preload lists, and with the
hashes masked the entry is 4 B smaller. Total 254,275 B -> **257,189 B**.
The typical task open 161,251 B -> **158,646 B** (25 files on both).

Thread follow-ups (measured against main at ede423be):
the thread reader (`list_thread` and the new comment-page read) moved out
of `ItemController` into a lazy chunk, `threadReader` (641 B), that only a
long task loads. The page-long reply drafts (`keptThreadUi`) and the
thread store's new rules (the own reply's reconciliation, the reader's
comment pages) must be there at every open, so they stay in the panel's
chunk and the shared thread store. `ItemPanel` 35,526 B -> **35,546 B**;
`threads` 962 B -> **1,117 B**; `Threads` 3,881 B -> 3,880 B; first load
69,574 B -> 69,581 B (from the hashed chunk names only: with the hashes
masked, the entry is the same); total 257,160 B -> **258,076 B**; the
typical task open 158,663 B -> **158,869 B** (25 files on both). After
review run 3 (measured against main at cb58ed07, after the merge of
#161): an owed reply file keeps its first upload's idempotency key, and
the read of the reply's files before a resend is gone. `ItemPanel`
35,494 B -> **35,570 B**; `threads` 962 B -> 1,163 B; `Threads` 3,887 B
-> 4,079 B; first load 70,657 B -> 70,652 B; total 262,023 B ->
263,111 B; the typical task open 157,701 B -> **157,950 B** (23 files on
both).

Typical-open headroom (measured against main at 65487dab
with main's checks and the fixture unchanged): two more parts of the panel
load on demand. **Relations** keeps its rows in its chunk, but loads the
item picker (`ItemPicker`, the combobox and the title search, now the
`ItemPicker` chunk) only for its forms: pointing at or focusing "Relate…"
or "Mark as duplicate of…" starts the load, and a form opens once the
picker is there. The focus goes into the picker's input only when it is
still on the button that asked; a failed load shows "Could not load the
task search" and the next click tries again. `looksLikeRef` moves to
`views/itemRef.ts` (`ItemPicker` re-exports it), so Relations does not
import the picker for it. **The question summaries** (`QuestionSummary`,
a structured wait's questions and a structured answer, with
`questions.css`) are `lazyPanel`s in `ItemPanel`, loaded only on a task
that has them. The typical task open 160,008 B -> **157,166 B** (25 -> 23
files). `ItemPanel` 35,854 B -> **35,493 B**; `Relations` 4,105 B ->
4,637 B; `capped` 2,297 B -> 408 B (`capped.tsx` only); new chunks
`ItemPicker` 2,082 B and `QuestionSummary` 842 B (+ its 733 B stylesheet).
First load 70,255 B -> 70,247 B. Total 260,262 B -> 261,438 B.

Lazy due picker (the UI budget plan, measured against main at 86f53856): the
menu kit (`ui/Menu`, `ui/Popover`, `menuFilter.ts` and their stylesheets)
leaves the task open. The due picker's popover (`DuePopover`) moves into
the lazy `DuePicker` chunk, and `DependenciesShell.tsx` no longer imports
`ui/Menu`. The Relations, Dependencies and due pickers load the kit with
their own chunk, and their buttons start that load on pointer-enter or
focus (`lazyPanel`'s `preload` for the due button), so a picker opens with
no "Loading …" frame. `item-detail.css` carries the icon primitive's base
rule (`.ui-icon`), which the panel got from `popover.css` before.
`Popover` is now a chunk of its own (the due picker needs only it). The
typical task open 163,175 B -> **156,222 B** (-6,953 B; 21 files). First
load 75,016 B -> 75,098 B; `ItemPanel` 36,177 B -> 36,217 B; total
274,944 B -> 276,090 B.

History of the first load: about 34 KB before the item panel; 50 KB with
it (phase 9); 54 KB with pull-request references; 61 KB with activity
history; 63 KB with the owner guard; 65 KB with dependencies; 67 KB with
owner activity; 68 KB with board roles; 69 KB with subscription levels;
72 KB with item fields; 75 KB with waiting on someone; 72 KB once the three
panels above became lazy; 75 KB with presence plus the lazy Members panel;
79 KB with attachments (their section lazy) and presence together;
80 KB (81,918 B) with @mentions (the renderer and history rows in the
entry; the autocomplete, the title and description editors and the save
notes lazy); 57 KB (58,582 B) once the item panel became lazy; 58,526 B
after the mentions follow-ups (the chip label and the notes check moved
into the panel's chunk); 59,326 B with task relations (the card chip, the
hidden Duplicate column and the cross-board slugs in the entry; the
Relations section lazy); 60,170 B with the create form (its buttons and
`createItem` in the entry; the form lazy); 59,103 B with the waiting quick
reply (the "Waiting on" section moved into the item panel's chunk);
59,080 B with comments only; 59,762 B with the unified view (its route,
the switcher's entry and the card's chips in the entry; the view lazy);
61,175 B with the signed-out states (the hello retry and the header chips
in the entry; how to sign in lazy); 61,439 B with the board filter menu;
61,906 B with the board settings page (the gear, the route and its CSS in
the entry; the page and the moved instructions editor lazy); 62,176 B with
the rich comment input (its rules in the stylesheet, the editor lazy);
64,076 B with cross-board dependencies (the select and Blocks in the item
panel's chunk); 64,707 B with the settings gate fixes (the membership error,
the navigation guard and the rename's route-key alias in the entry; zlib
figures from here); 66,543 B with the primitives kit (the shortcut registry,
`Portal` and the menu rules in the entry; the Menu core in `UnifiedView`); 70,959 B with moving a task to another
board on main at 0db1a4a (the store rules, `movedRoute` and the kit field
and dialog rules in the entry; the dialog lazy); 77,529 B with it on main at
7da3239 (after the P2a shell, #86; the closest yet to the 78 KB alert line);
then down to 71,143 B on main at 3c137c4 with the Markdown renderer lazy and
the link-safety rules in `safeLinks.ts` (PR #90; the
renderer a 6.4 KB chunk); the PR B moves the switch question and the unsaved-changes
question into the lazy `prompts` chunk and keeps the history lifecycle, the
draft registry, the in-app link guard, the app-wide `beforeunload` and the
non-human rollback in the entry (+85 B: 77,614 B on main at c81228c).

The daemon serves the files uncompressed: over loopback compression buys
nothing, so the budget is a proxy for parse and execution cost, not transfer.
No component library, no CSS framework, no runtime dependency besides
`solid-js` without a decision record.

## CSP and security constraints

Every board UI response except the fixed report shell carries
`Content-Security-Policy: default-src 'self'; connect-src 'self'; img-src 'self' blob:; frame-ancestors 'none'`,
`X-Frame-Options: DENY` and `Referrer-Policy: no-referrer`. Consequences:

- No inline `<script>` and no `style="…"` attributes in HTML or JSX string
  form. Set styles through the CSSOM: Solid's object form
  `style={{ transform: … }}` (it calls `style.setProperty`) is fine;
  `style="…"` strings and `setAttribute("style", …)` are blocked.
- No `data:` or external URLs for scripts, styles, fonts or images
  (`assetsInlineLimit: 0`); everything is a same-origin file under
  `assets/`, served `immutable` because the names are hashed. The one
  exception is `img-src blob:`, for attachment previews (an object URL of
  bytes fetched with the bearer header; see "Attachments").
- No cookies. The token is a human agent's (ARCHITECTURE §9): it comes
  from the `#token=` fragment of `board web --as <human>`, lives in
  `localStorage` (`board.token`) and is sent as `Authorization: Bearer`
  with `Board-Protocol: 4` on every request, including the `fetch`-based
  event stream (no `EventSource`). The header shows the agent `hello`
  resolved it to (display name, else name, and kind).
- Across tabs, the UI keeps at most four SSE requests open per origin. The
  same limit covers board and inbox feeds. Extra feeds read events from their
  cursor about once per second and check for a free slot every five seconds.
  A failed stream releases its slot and reads from the same cursor. The UI
  aborts a short read or a wait for SSE headers after five seconds. An open
  stream that sends no bytes for 30 seconds (two heartbeats) has failed.
  Polling feeds refresh presence every 15 seconds.
- **A `#token=` link never switches identity on its own**.
  Every token parameter leaves the address at once (`stripToken`, before
  anything else reads it; `linkToken.ts` finds them in the fragment and
  the query, at any position, with `&`, `&amp;`, `?`, `%26` or `%3f`
  separators, the key in any case or percent-encoded; not `token%3D`, `;`
  separators or a parameter after a second `#`), on the first load
  and on every move to another history entry (a link pasted into an open
  tab, Back, Forward). A link with more
  than one distinct token, a malformed escape, another spelling of the key
  or a token in the query is not valid: nothing is picked, the tab shows
  "This sign-in link isn't valid" and keeps who it is. A valid token is
  adopted silently (a new session) only when the link
  carries the tab's own session token, or the tab has no session (or the
  daemon rejected it) and storage holds no other token; on the first load,
  the token the tab is about to use is the stored one. Every session, from
  any source (a link, the stored token, a reload), must sign in as a human
  agent (storage proves nothing: a build before PR #93 stored any agent's
  token; PR #93 gate and its re-check). A `hello` that names another kind
  rolls the session back the same way, and a link that arrived under that
  first-load session then goes on as under a stale stored token (a stored
  bot's token under a human's link signs the human in). A `hello` that
  names no agent (a daemon before the field) leaves a stored token's
  session signed out ("Not signed in"); a link's token must name a human.
  A link's own session is vetted first: its `hello` says so before
  any view mounts (no extra request), and anything else is rolled back,
  its token forgotten (`forgetToken`, only while it is still the stored
  one), the tab signed out, with the "isn't valid" notice (
  #79's case of the listener's origin with nothing stored). Such a token is
  stored only once that `hello` names a human, and only compare-and-set
  (`keepTokenIf`): over nothing or, after the viewer chose Sign in, over
  the token stored then; a token that is already stored is not written
  again. An adoption without asking (the
  tab's own link included) never replaces another token, so a token another
  tab stored meanwhile is never overwritten;
  until then a `hello` that failed some other way leaves the tab checking,
  with no views. Every write of the stored token (`keepTokenIf`,
  `forgetToken`) takes one same-origin Web Lock
  (`navigator.locks`, `board.token`), so another tab's write never falls
  between a read and a write (localStorage has no compare-and-set). App
  writes no token without a compare: a write decided from a read outside
  the lock could land over another tab's newer token. Until
  its queued writes land, the tab reads storage through them (a queued
  forget hides only its rejected token), so
  a token another tab stores meanwhile still makes a link ask. For a signed-in tab
  storage is never the reference after that (another tab may have stored
  another token); a signed-out tab checks it so another tab's stored token
  is never overwritten unasked. Otherwise the tab stays who it is (and
  where it was) and asks (`views/TokenSwitch.tsx`, `token-switch`, in the
  lazy `prompts` chunk): "Sign in as Display Name (@other)? You're signed
  in as @current." The other agent comes from `hello` with the
  link's token on a separate `ApiClient` that never becomes the session's
  and never stores it, and is named the way the header names the tab's
  (display name, `@name`, and its kind, `token-switch-kind`). `board web`
  issues links for human agents only, so a token that signs in as any
  other agent (or none), or that `hello` rejects, gets the same "isn't
  valid" notice with OK only. Stay (`token-switch-stay`) is the primary
  button, focused, and is what Escape, a click outside and Enter on it
  do; it drops the token unstored. "Sign in as @other" (`token-switch-confirm`,
  secondary: Linear's convention for a risky confirmation) stores it,
  starts the session and shows where the link pointed. Only a person
  confirms, and not by accident: a click page script made (`isTrusted`
  false), a held Enter or Space's repeat, and any activation in the first
  400 ms after the question appears (`ARM_MS`; a click already on its way
  when it opened; the button is `aria-disabled` with `data-armed="false"`
  meanwhile) are ignored. A new link is a new question, armed afresh. With
  unsaved drafts (any registered editor, see "Unsaved drafts" below), the
  unsaved-changes question comes first (Keep editing drops the token), and
  Confirm asks again unless the viewer already chose Discard for this link
  and nothing was edited since (`navGuard.ts`'s edit count, over every
  registered editor: one count for the tab that never restarts, so an
  editor mounted later can't match an earlier one's mark). Every adoption,
  every new link, Stay and Confirm start a new generation that voids the
  pending candidate: a late `hello` answer for an older link reopens
  nothing, and a session rejected later never adopts it (a 401 while the
  question is open closes it); only a candidate that arrived while the
  tab's session was still unconfirmed (the first load's stored token) is
  adopted when that session is rejected, and then only if storage holds no
  other token (else it asks). Every storage call is guarded: storage that
  throws counts as none, and the tab keeps its in-memory session (or shows
  "Not signed in"). The token is never shown or logged.
- **History is one lifecycle with the token**. App strips
  and numbers each history entry in `popstate`, which fires before
  `hashchange`, between two entries with one address (where no
  `hashchange` fires), and, for a new entry, inside the `location.hash =`
  that makes it (the HTML standard's fragment navigation; `hashchange` is
  queued). So a token leaves each entry while that entry is the current
  one: links set in one go (two `location.hash =` before any `hashchange`)
  leave no entry holding a token for Back to find, and no traversal revives
  a candidate the tab dropped. The decision waits for `hashchange` and is
  made once, for the newest entry only; an older event of such a burst, a
  refused move and its undo are not passed on to the views (App's listener
  runs first), so an item panel following its attachment in the address
  never sees an address that is about to be undone. A link that is refused
  (Keep editing), asked about, or not valid is undone like any refused new
  entry: the tab goes back to where it was with `history.go`, and the
  link's own entry, without its token, stays ahead as Forward, so no copy of
  the page's address is ever left behind (PR #88 review run 1: with a copy,
  Back between the twins fired no `hashchange` and the tab's position
  drifted). An adoption after that (Discard, or Sign in) shows where the
  link pointed as the entry after the current one, which replaces the
  link's entry left ahead: no entry is added and none duplicated. One undo
  traversal at a time (PR #93 gate): a move refused while an undo's
  `history.go` is in flight issues no second one (its distance, from the
  entry shown, would apply after the first and overshoot); the landing
  aims again from where it really arrived, by the entry's own `{ i }`, at
  most twice, and a newer move that goes ahead meanwhile becomes where it
  ends. What the viewer confirms meanwhile (Discard, Sign in) waits for that
  landing and then runs from there, never as a second traversal beside it;
  an undo that ends elsewhere, or a move that goes ahead, drops it (PR #93
  gate re-check) An edit made between the consent and that run (typed
  while the undo was in flight) asks again first: the edit count is taken at
  the consent (PR #93 gate re-check 2). Every history write's address is absolute with the page's own
  origin (`address.ts`'s `here`): a page opened at a path that starts with
  `//` (`http://<listener>//other.example/`) would otherwise write an
  address of another origin, which history refuses (a SecurityError, the
  token left in the address; PR #93 gate).
  While the hosted access-end notice is active, `main.tsx` calls `stripToken`
  on `popstate` and `hashchange`. It discards the result.
- **The questions are a lazy chunk** (`views/prompts.ts`: `TokenSwitch` and
  `UnsavedPrompt`). App starts fetching it as soon as a link is being
  checked or a draft blocks a move, so the question usually shows with the
  `hello` answer. Until it is in nothing is asked, adopted or left (the
  safe state: not adopted); a failed fetch shows a small fixed notice with
  Retry (`lazy-error`, `lazy-retry` in `.prompt-host`), and the link stays
  unadopted until a question is answered.
- **Access links in agent-written text are not links, and show no token**
 . `safeHref` refuses a URL that would hand an
  access token to this daemon (`accessLink`): this page's origin, or
  `http:` with a host the daemon answers for (its Host allowlist:
  `127.0.0.1`, `localhost`, `[::1]`) on this page's port, with a `token=`
  parameter in the fragment or the query in a spelling `linkToken.ts`
  finds (`#token=`, `#/b/x&token=`, `%74oken=`, `TOKEN=`, `&amp;token=`,
  `%26token=`, `%3Ftoken=`). The host is compared after `new URL`
  normalises it, so `LOCALHOST`, `127.1`, `2130706433`, `127.0.0.1.` and
  `[0:0:0:0:0:0:0:1]` count; no alias is added beyond that. Any other
  `127/8` address (another service), `0.0.0.0`, `localhost.` (the browser
  keeps the dot, and the daemon answers that Host with 421), an IPv4-mapped
  `[::ffff:…]` and `https:` stay links: none reaches this daemon. Not
  recognised, and so neither adopted nor neutralised: an encoded `=`
  (`token%3D`), `;` separators and a parameter after a second `#`.
  Relative references (`/#token=`, `#token=`, `#/b/x&token=`,
  `/b/x?token=`, a protocol-relative `//localhost:P/#token=`) never become
  links; `accessLink` resolves them against this page's origin and applies
  the same check, so they count as access links (`/\host` resolves to
  another host and does not). Every link from agent text goes through
  `safeHref` (Markdown in descriptions, comments, instructions, inbox bodies
  and attachment previews; item link chips); the other `href`s are built
  from slugs and numbers (encoded) or point at GitHub. An access link
  renders, in a muted `span.unlinked` titled "Sign-in link removed", as the
  author's label, or with none (an autolink, a bare URL, a bare relative
  reference at a word boundary, an untitled link chip) as its destination
  with each token value replaced by `…` (`http://127.0.0.1:4740/#token=…`,
  `#/b/x&token=…`; `safeLinks.ts`, one edit per value, overlapping edits
  merged; `scanTokens` is the one scanner, reporting each value's exact
  range, so what is recognised is exactly what is redacted). Only the value
  goes: it ends at the first character a token cannot hold (`board` issues
  `bat_` and lowercase base32; word characters, `-` and `%` escapes count,
  but not an encoded separator `%26`, `%23`, `%3F` or `%3D`; a sentence's
  `.` stays), so a `)`, `]` or quote after it stays. Each destination in a
  run is judged on its own (a second URL glued on, a Markdown destination
  after `](`), so another site's link next to an access link keeps every
  parameter; a daemon access URL inside another site's URL (in its query)
  is redacted too, which changes that link on purpose: a credential is
  never shown or sent.
  Path-relative and query-only references (`./#token=`, `../#token=`,
  `?token=`) resolve against this page the same way. `parseMarkdown`
  redacts its whole source first (`redactTracked`, which keeps mention
  offsets on their names), and again after parsing (defense in depth): in
  each run of inline content the pieces' text is joined in reading order,
  redacted, and the edits applied back, so a backslash-escaped `bat\_…` or a
  token split by emphasis or inline code is caught whole, and a link whose
  `href` would carry a token becomes an unlinked, marked span. Code spans
  and blocks are redacted too, since a token there is as much a credential.
  A `token=` key counts only as a parameter of its own, so `csrf_token=` or
  `mytoken=` keeps its value. A token in `board`'s own format
  (`bat_` and 52 base32 characters) is redacted wherever it stands, also
  percent-encoded (`%3Dbat_…`, `ba%74%5F…`: found in the decoded text,
  redacted in the raw text), and a link chip whose target holds one is
  never a link, so no `href` holds it either. It is also found **wrapped
  across a line break**: one soft break, `\` break,
  CRLF or CR between any two of its characters, the token going on right
  after it, so a blank line (a new paragraph) never joins two blocks' text.
  After a break, the next line's **continuation syntax** (any blanks, Unicode
  ones included, and `>` quote markers) is left out of the scan, and so are
  blanks right before a break, which hang unseen in pre-wrap text
 , so a token
  wrapped onto a quote's next line or an indented line (a list item's
  continuation) is found in plain text too, where a reader joins it; a new
  list item is a new block, as a blank line is. In Markdown the post-parse
  pass also sees each run joined with its breaks once the prefixes are gone.
  **Invisible characters** inside a token never hide it:
  the scan reads the text through Unicode format characters (category Cf:
  zero-width spaces and joiners, the soft hyphen, bidi controls, tag
  characters, U+FEFF), default ignorables (variation selectors, Hangul
  fillers), combining marks (Mn, Me), U+FFFC, and U+2028 and U+2029 (headless
  Chromium draws both separators as nothing and breaks no line at them, even
  in pre-wrap text; a line start follows each, for a browser that does
  break), raw or percent-encoded (`%E2%80%8B`). Where it left one out, and
  where a piece of rendered Markdown starts (a code span, emphasis: the post-
  parse pass passes those `edges`; the #148 gate), still ends a token, so
  one between a
  token and a letter (`bat_…`, U+200B, then a letter) keeps the token
  apart, as before; both readings are one scan (PR #148 review run 1). A
  line start is judged decoded, so `>%20` or `%3E ` is continuation syntax
  too. All of it is one scanner (`safeLinks.ts`, `decodedView` and
  `tokenMatches`):
  every surface redacts through it, on the text it shows. The board
  activity's comment and question excerpts come from the rendered text
  (`markdownText`: `parseMarkdown`'s blocks, redacted, with no Markdown
  syntax), never from the raw source; the inbox shows a message as plain
  text, so its text as written is the text shown. A resolved thread's
  excerpt is the first line of that redacted text, cut where the redactor
  says a token that the line ends inside starts (`cutTokenStart`, below);
  nothing else is masked, so a named limit stays visible (gate 2, G2-8). An item title is scanned joined
  with the mention labels that the page puts in it, each label's start a
  piece edge (`titleParts`, `redactParts`; gate G2 of the #113 token gate).
  A route's slug and its `?q=` search are redacted when the route is read
  (`route.ts`), so no link, search box or address rewrite carries a token
  from a crafted link; the preview's Copy link writes the address redacted,
  and every history write redacts the address it takes (`address.ts`,
  `here`; gate G3 and the spec's hash and history surfaces). **Every exit
  goes through one module** (`egress.ts`, gate 2: G2-3, G2-5): each
  clipboard write and copy event (`writeClipboard`, `setClipboardData`),
  each history write (`pushAddress`, `replaceAddress`) and each hash write
  (`setHash`) redacts the final string right before it leaves. Each
  arrival (the first load, popstate) cleans the address even with no
  `token=` parameter (`stripToken`; replaced, not pushed). A known limit:
  history entries from before the page loaded cannot be rewritten; the
  arrival clean replaces only the current entry. `markdownText` scans the
  text it puts together (two blocks join with one line break), and a toast
  is scanned when it is added. A structure test (`markdown.test.ts`) reads
  the app source and fails on any raw clipboard use, `setData`, history
  write, hash assignment, `location.assign` or `location.replace`, or
  `window.open` outside `egress.ts`. A pending
  upload's file name and a board-load error are redacted where they show
  (gate G4). The redactor's edit lists are merged run by run in text order
  (no sort), and mention offsets map through the edits with a forward
  pointer (gate G7). The app writes no tab title, no console text and no
  browser notification, and its history state holds only positions.
  **The scan reads text as the daemon's matcher does**
  (`board_core::secret`). Both sides run the shared vectors
  (`crates/board-core/tests/vectors/token-shape.json`, the last block of
  `markdown.test.ts`). First, the scan decodes HTML character references:
  numeric ones (with or without `;`) and the named ones in
  `tokenEntities.ts`. Then it decodes `%XX` escapes: an ASCII byte, a UTF-8
  sequence, or an overlong form of an invisible character. Then it decodes
  the references that the escapes revealed. Each pass runs once. Last, it
  reads each character in its NFKC form (fullwidth and mathematical letters,
  ligatures). Each decoded character keeps the raw span that it came from,
  so the redaction removes the match from the text as written.
  `scripts/gen-token-entities-ts.mjs` generates `tokenEntities.ts` from the
  daemon's table (`secret/entities.rs`). The table keeps only the
  references whose value can join a token: 456 of the 2,125 with `;`, and
  all 106 without it. **The table is a lazy chunk**, out of the first load.
  The first `&` and letter that is not `amp` or `AMP` loads it, once;
  numeric references and the ampersand reference are read without it. Until it arrives, such
  a reference is pending, and the scan is fail-closed: it hides the whole run
  of text around the reference that a token can run through, when that run
  can hold the 52 characters of a token. A pending reference can have any
  value, also one that a later pass joins with what follows it, so the run
  goes through base32, `_`, `\`, line breaks, and every letter, digit, `#`,
  `;`, `%` and `&`; and next to the construct around a pending
  reference, which can decode to a line break, it also goes through blanks
  and `>`, which can be held blanks or continuation syntax there
  (`withheld`; each pending reference counts as `MAX_VALUE`, 3, plus its own
  length). Short text with a named reference (a copyright sign, say) stays
  readable. A reactive view
  that hid text redacts it again when the table arrives (a Solid signal). A
  failed load keeps the text hidden. The editors' lazy loaders wait for a
  load in flight (`tokenTableSettled`), so an editor projects its text
  (`tokenProjection.ts`) with the table.
  A result that is not reactive keeps the hidden form: a copy made before
  the table arrives can hide more than the page then shows. That is
  over-redaction, never a leak. The scan also reads the text as
  written, with nothing decoded. Decoding can put a letter next to a token
  that a reader of the raw text sees whole (a named reference that decodes
  to text ending in a letter). A letter or
  digit before a token touches it only where the raw text shows it touch
  too. A character that NFKC expands into several (U+2105, a ligature)
  touches a token at neither end, as a reading without NFKC shows the
  token alone; a token that ends inside an expansion still touches it. The source pass of `parseMarkdown` also reads the source with runs of
  inline marks (`` ` ``, `*`, `_`, `~`) left out, each as an edge. There,
  `bat` and a mark run that holds an underscore reads as `bat_`, and a
  backslash shows the punctuation that it escapes. The post-parse pass reads
  the rendered text in this reading too, but there a mark run counts
  only where it touches a piece edge (a mark that a reference or escape
  decodes to as well), where the parse joined text (link
  syntax removed, say), and a backslash is not an escape: inside a piece,
  the source pass has read the marks and escapes already, and a `*` that the
  page shows inside a piece is not a mark.
  After a token, the scan tries again one character on, so a token that
  overlaps it (a piece edge can make one `b` the end of one token and the
  start of the next) is found too (the #164 gate). **Escapes: the boundary
  rule** (from the #164 gate's Opus report, Q4). The page
  can show an escape decoded or as written, and `%` is in no token, so the
  as-written reading matters only at a token's two ends. The scan reads one
  decoded view, in which an escape that a piece edge falls inside is decoded
  whole. At a token's end, a character that came from an escape ends it, as
  the page shows that escape's `%` there. At a token's start,
  the scan makes one anchored try from each place inside a decoded escape
  where a `b` can show a token: right after a piece edge in the escape (a
  code span that starts inside an escape, say),
  and right after the `%` of an encoded invisible character's last byte
  (the page shows that `%` and the letters after it). A try reads the rest of that
  escape as written, then the decoded view from the escape's end; it reads
  at most one token's length, so the scan stays linear. The tokens of the
  view and of the tries all go. **The same rule covers references**:
  a numeric or named reference, and one that escapes
  revealed. At a token's end, a character that came from a
  reference ends it, as the page shows its `&` there. A try
  starts at each piece edge inside any decoded construct. A `b` there is
  read as written. A reference or escape that starts at the edge is read
  decoded, because the passes can join it into the construct before it: an
  escape cut short before a reference, or a reference cut short before an
  escape. A try reads the rest of the
  construct fresh and decoded, in the same reading as its view (plain or
  Markdown), then the view from the construct's end. The rest of a
  construct holds no `_` or `\`, so a token takes at most `bat` from it: 64
  characters as written decide, and one long construct (a numeric reference
  with leading zeros) is read whole, once. So each try reads at most
  one token's reach in view characters, and the scan stays linear. The test
  backstop does not read the same way: it has its own, stricter detector
  (gate G6; see "The token backstop is test-time only" below). A scratch
  brute-force oracle that reads every escape both ways (all 2^n readings,
  n <= 8) found the same tokens as the scan, in both directions (the
  counts are in the PR descriptions). One known
  over-redaction remains, for crafted text only: when a try's escape is
  skipped at a line start (an escaped vertical tab), the view also skips the
  `>` markers and blanks after it, so the try can read `b`, `>`, then
  `at_…` as a token that the page splits.
  **The spec** (the owner's choice): the exact reading,
  no extra hiding. The web hides the payload of each token that the
  daemon's write-time matcher reads in the same text: references
  (numeric, named, legacy without `;`; `&amp;` one level more), then
  escapes, then the references that the escapes revealed, then NFKC; gaps
  (invisible characters, mark runs, one line break with its blanks and
  continuation, a backslash escape); piece edges inside a construct read
  both ways. Named limits, never hidden: a construct that needs more than
  these steps (a second round of escapes, a reference that a reference
  reveals, a longer chain, escapes before references, an invisible
  character inside an escape), a body over 52 characters or broken by a
  visible separator, and a letter or digit as written right before the
  prefix. A known limit: a plain-text surface other than the attachment
  preview reads its text as plain text, so a body that an inline mark
  splits shows there; PR #173's write-time guard refuses such text in a new
  write, and a one-time stored-text pass (a follow-up) covers text stored
  before it. The attachment preview reads in both readings, complete and
  capped, because the daemon checks uploaded UTF-8 text only against active board tokens. The only extra hiding is the pending table: its load fails
  after 10 seconds or on an error (`TABLE_LOAD_TIMEOUT_MS`), and a failed
  load keeps that text hidden until a page reload. The spec
  also covers these cases: a mark run counts the gaps next to it, the
  Markdown reading finds an underscore before a hard break, a Markdown
  field's editor projects in the Markdown reading, a try reads the first
  construct at its start once and stops when that cannot start a token,
  and a ligature's second letter never ends a token. A cut text (a capped preview, a resolved thread's line)
  asks the redactor where a token that it ends inside starts
  (`cutTokenStart`: the tail redacted with a probe for each missing body
  length; gate G5). The shared vectors define a step builder (the file's
  `builder` note; `buildVector` in `testForms.ts`, test-only): the daemon
  and the web build each step-built case byte for byte, check its SHA-256,
  and fail a case with an unknown step by name; `applies` names the side a
  case runs on. Gate 2 fixed, each with a row: while the table is pending
  or failed, a character that came from a construct never ends the hidden
  run around a pending reference, and it counts as an unresolved value
  (G2-1); a mark run's edge check reads from the character before its gaps
  to the one after them, so collapsed invisible characters never hide a
  piece edge (G2-2); a construct that a capped read leaves unfinished
  after the decode steps (a reference, an escape, or one that an escape
  reveals) is never shown, and the cut probe reads only the text before it
  (G2-4); a try inside a long construct reads it in
  doubling windows and stops once the part that no cut construct can
  change is not a token's start, so the work stays linear (G2-6); and the
  backstop skips a decoded mark (a backslash too) as a written one
  (G2-7).
- **Plain-text fields show no token either**. Every
  agent-written string the UI shows goes through `redactText`, in text and
  in the attributes it sets (`title`, `aria-label`, `alt`, `data-*` and the
  rest): item titles (cards, the panel heading, pickers, quick open,
  history and activity rows, the waiting list, link chips, relation and
  dependency lists, the unified view, Find PR), message subjects, senders
  and ref links, attachment names (chips, list, preview), custom-field keys
  and values, board names and descriptions, status, label and project names
  (columns, chips, filters, options, settings rows, the move dialog), agent
  display names and handles (`agentLabel`, `mentionLabel`, presence,
  members, owners, mention options and chips), wait questions, a
  structured wait's parts (headers, option labels and descriptions, the
  asker, question ids in `data-question`, the preview of what will be sent,
  the answer's summary in the feed, and the answer box's label and
  placeholder; a context link to this daemon carrying an access token, or
  any URL holding a board token, is text, never a link: `contextHref`),
  toasts, drag announcements and the panel's notices. The exception that showed
  item titles and inbox subjects as written is gone: a credential is a
  credential in a title too. Redaction is display-only: requests, filters
  and routes use the raw values the stores hold, which are never
  rewritten, and an option's `value` is an id or an index (the unified
  view's label filter), never a name. A Markdown mention's label and its
  `title` are redacted, and the label is a piece of the post-parse join
  (P1-2). A handle shaped like a board token (`bat_` and 52 base32
  characters is a valid handle) is redacted like one: its mention still
  renders as a mention, `@bat_…` (the parser keeps a span that reads as the
  handle redacted), and no attribute holds it: a mention suggestion's
  `data-agent` and a comment-editor chip's `data-agent` are the agent's id,
  and RichInput keeps each chip's handle in its own memory for serialising.
  Agents, the CLI and the API get raw data; the address bar is #93's.
- **Editors show a marker for each token** (P1-3;
  `tokenProjection.ts`, loaded only with the lazy editors). An editor that
  opens on text holding tokens (the description, the title, a field's
  value, the instructions, a board's name and description, a status's or a
  label's name) shows each one as `‹token hidden N›`, keeping the `bat_`
  prefix or the `token=` key, and a one-line note under the control
  (`TokenNote`, field help, `data-testid="tokens-hidden"`, which the
  control names with `aria-describedby`): "N sign-in tokens are hidden
  while you edit; they're kept unless you delete their markers." The raw
  values live only in the editor's `restore` closure, never in the DOM, an
  attribute, storage or a log. A save puts the first occurrence of each
  marker back as its token, so untouched text round-trips exactly; a
  deleted marker drops its token; an edited marker, a second copy and
  anything typed (a token included) are saved as typed. Marker numbers the
  text already holds literally are skipped, so a literal marker is never
  read as a token. Unsaved-change checks compare with the projection, so
  opening an editor is no change: the instructions, General, and an open
  status or label edit (its name against the projection, its category,
  colour, group or applies-to against what it opened on) count as unsaved
  only once changed. What the viewer types is theirs and is
  not projected.
- **A copy writes no token** (P1-3). One `copy`/`cut` handler on the
  document (`copyRedaction.ts`, in the entry) steps in only when redaction
  changes the selection's text: then it writes the redacted text as
  `text/plain` and prevents the default. Any other copy is the browser's
  own, HTML flavour included (the page shows no token, so that is almost
  every copy). A selection in a text field (an input or a textarea) is
  read by its offsets and redacted the same way (PR #106 gate: a field can
  hold a token the viewer pasted or a pick wrote); a cut then also removes
  the selection through the browser's editing (`execCommand("delete")`,
  so Undo brings it back; where that command is gone, `setRangeText`
  removes it, and Undo can't bring that cut back) and fires `input`, so
  the field's draft
  follows. Any other contenteditable is left alone; RichInput's own copy and
  cut always write `redactText(serialize(…))`. A code block's Copy button
  copies the rendered, already redacted text. The copy path has no piece
  edges, so a token that only markup splits out of an escape (a code span
  that starts inside an escape) is hidden by the render, not by the copy; see
  "Escapes: the boundary rule" above.
- **The token backstop is test-time only** (`e2e/backstop.ts`): every e2e
  spec imports `test` and `expect` from it, and an auto fixture runs a
  `MutationObserver` in every page of the test's context that flags (never
  rewrites) a board-format token in a text node outside an editable
  region, in all such text joined in page order (a token split across
  adjacent elements, checked in the same callback, before a later task can
  take it away), in any attribute (an attribute write is checked at once),
  in a form control's value, when the control is added and on every script
  write of `value` that changes it, and in what a script writes to the
  clipboard (`navigator.clipboard.writeText`, a copy event's `setData`);
  text that stops being editable (`contenteditable` changes) is checked
  again, its subtree and the joined text (Solid sets it as a property;
  typing is not checked). Each batch walks each added subtree once. Its
  detector is independent of the redactor's rule (gate G6) and needs no
  entity table: after NFKC and one line break joined (with its blanks and
  `>` markers), one linear walk keeps every partial match at once, where
  each `%` or `&` construct may stand for 0 to 3 token characters or show
  as written, and invisible characters, separators, Markdown marks and
  underscores may stand between them; any case, no edges. A hit reports only
  where it was, and fails the test after it runs. A split across two lines
  (a revision diff's rows) is caught by `security.spec.ts`'s checks, which
  look for each fake whole and by halves, as booleans. It is
  never in the UI bundle: no idle work in production. Otherwise the token is
  in no text node, attribute, filled form control or copy; other origins
  stay links (`markdown.test.ts`, `security.spec.ts`).
- A 401 (missing, unknown, rotated or disabled token) forgets the token
  (only if it is still the stored one: another tab may have stored a newer
  token since, `forgetToken(rejected)`) and shows "Not signed in" with "Run `board web --as <your human agent>` for a
  new link." A 403 keeps the session and shows a short "Not allowed" toast.
- **Who the tab is signed in as** (`session.ts`, `SessionManager.identity`,
  unit-tested): `signed-in` when `hello` named an agent, `signed-out` when it
  answered without one, `reconnecting` when it failed for another reason than
  a 401 (the daemon restarting while the tab loaded). No view mounts, and no
  board data request goes out, until a `hello` has answered and named a
  human agent (PR #93 gate re-check 2): reconnecting, the tab shows the
  reconnecting screen (`connecting`, `data-state="reconnecting"`,
  "Reconnecting…") with no views, and `hello` is asked again after 1, 2, 4,
  8 and 15 s, then every 30 s, and at once when the window regains focus.
  The answer mounts the views without a reload, once it names a human (a
  non-human agent is not valid, above). Scroll positions are kept across a
  heal of mounted views (`scrollKeep.ts`: each scrolled element, found again
  by its place in the DOM, is scrolled back once its content has loaded,
  unless the viewer has scrolled it meanwhile). A `hello` that answers
  without an agent (a daemon before the field) mounts the views signed out:
  the header's chip (`signed-out`) and a "Not signed in"
  chip (`data-state="signed-out"`) opens how to sign in (`sign-in-panel`,
  the lazy `SignInHelp.tsx`: the `board web` command and a Copy button; Esc
  from the chip or the help closes it and puts focus back on the chip). Not
  signed in either way, "Waiting on you" stays in the header, disabled
  (`aria-disabled`, its title says why; `waitingEntry`), and the panel's
  "Waiting on" section is read-only: the wait, if any, with "Sign in as @x to
  answer" (`waiting-sign-in`), and no Ask, Clear or reply.
- Text written by agents (titles, label names, owners, agent names, inbox
  subjects and bodies, link titles) is rendered as text through JSX
  expressions, never `innerHTML`. Markdown (item descriptions, comments,
  status-change messages, board instructions) goes through the renderer
  below. Label and status colors are accepted only as CSS hex and set as
  custom properties through the CSSOM.

## Task references in saved Markdown

Signed-in views enable references with `item.resolve_refs`.
Saved descriptions, comments and thread replies use the item scope.
The instructions panel, join prompt and settings read view use the board scope.
Editors, drafts, previews, wait questions, structured answers and feed excerpts
keep the original text. No write uses the rendered DOM.

`views/Markdown.tsx` checks the raw text before loading `views/TaskRefChips.tsx`
and its CSS. A normal open loads neither file. The initial render uses ordinary
Markdown. `taskRefPass.ts` scans the sanitized tree. It accepts `slug#number`
in one prose leaf. It skips code, mentions, escapes, links and URL-like runs.
Each document supplies at most 50 distinct strings. For a hit, the renderer
sweeps the whole run again with the current reference, space and title in
reading order. It redacts the link name and tooltip too. It charges each chip
against the Markdown node limit. Source links still require `safeHref`.

`store/taskRefs.ts` keeps up to 2,000 active strings per panel in memory.
It sends 1 to 100 distinct strings per `resolve_items` call. It uses only
the exact reply row. An alias never inherits access from another spelling.
An omission or read error leaves plain text. The link uses the current slug
on the same board and the stable board ID across boards or in an ID route.

Events invalidate entries by sequence and item ID. A move or deletion hides
the link. The panel rejects a read that a newer event overtook.
A reload, blocked panel, identity change or store change discards the stored reads.
Focus, visibility and a 30-second visible timer refresh foreign references,
aliases and misses. Hosted panels recheck all entries on these triggers.
The last document releases the listeners, timer and outstanding request.

## Unsaved drafts

Every editor holding a draft that a move or a session switch would drop
registers it with the tab's draft registry (`navGuard.ts`, in the entry,
framework-agnostic): `registerDraft(place, dirty)` when it mounts (removed
on cleanup), and `countEdits` as its root's `ref` (any input, change or
click inside counts as an edit, for the Discard consent below; the rich
input also counts each change it makes itself with no DOM input event, a
paste, a drop, a cut, undo, a pick, and each file pasted or dropped into
it). Registered
:

- each board settings section, under its name ("General", "Instructions",
  "Statuses", "Labels"; nothing counts once access is lost), through the
  page's `trackDirty`;
- the comment box, "a comment": text typed or files chosen;
- comment threads, "a reply": the page keeps each thread's draft (text
  typed, files chosen, its idempotency key, a reply in flight) for its
  life, by account, store, item and root (`keptThreadUi` in
  `threadRoot.tsx`), so a task switch, a panel close or a session switch
  loses nothing and asks nothing, as for the structured answers below; one
  registration for the unload only, so a reload or closing the tab warns
  while any thread holds a draft (see "Comment threads");
- the description editor, "the description": a draft changed from the text
  it opened with;
- the title editor, "the title";
- the create form, "the new task" (or project): a title, description,
  project, labels, owner or subscribers;
- the "Waiting on" quick reply: its text is kept for the page's life
  (`replyDrafts` in `waitingState.ts`), so a move or a switch asks
  nothing, and one registration at the top of `WaitingSection.tsx`, for
  the unload only, warns on a reload or a tab close while any text is
  kept, also after its section unmounted; its chosen files are not kept
  and ask before a move, "a reply's files"; and the open Ask form with a
  question typed, "a question to ask";
- the item panel's link form, "a link" (a target or a title typed), the
  pull-request input, "a pull request", and the move dialog's message, "a
  move message" (PR #93 gate);
- the structured answers, "an answer": the page keeps each one for its
  life, wherever the viewer goes (`questions.ts`'s `draftStore`, per agent),
  so a move or a switch loses nothing and asks nothing; they are registered
  for the unload only (`registerDraft(…, "unload")`), so a reload or closing
  the tab warns while any answer is kept unsent, also after its form
  closed. A form with no store key asks as an editor does.

App consults the registry on every hash change it did not make itself
(typed, Back, Forward, `location.hash =`, a pasted link), on in-app link
clicks (stopped before the address changes, so a refused click adds no
history entry), and before Confirm on the switch question. Then it asks one
question, its own (`views/UnsavedPrompt.tsx`, in the lazy `prompts` chunk
with the switch question; the test ids are the ones the settings page's
used to have, `confirm`, `confirm-cancel`, `confirm-ok`): "Discard unsaved
changes?", naming every dirty place ("You have unsaved changes in a
comment, the description.", `unsaved-sections`). Keep editing is focused
and is what Escape does: the drafts stay. Discard changes goes on (to the
address, a refused Back or Forward redone, or a pasted link's decision).
When nothing is left unsaved while it is open (a save in flight lands,
settings access is lost, the editor closes), the leave goes ahead as on
Discard. A session change (a switch, a 401, a heal) closes it without going
on, and so does any navigation App carries out meanwhile (`moveTo`): a
leave a newer move made moot is dropped, never carried out late by a
question that loads after it. When the switch question opens over it, the
keys are the topmost question's (`modalStack.ts`). It is portalled onto the modal layer after any open dialog (such as the create
form) and takes the keys first, as the switch
question does. This follows Linear, which asks before an unsaved comment is
left. Closing or reloading the tab with any registered draft unsaved gets
the browser's `beforeunload` warning (App's, for every editor and the
kept answers). The field, label and relation inputs aren't registered.

## Markdown

Descriptions, comments, history messages and the board instructions are
rendered by `markdown.ts` (parse to a tree) and `markdownDom.ts` (build DOM
nodes); `views/Markdown.tsx` wraps them. The rule: **no HTML sink, ever.**

- The builder uses only `createElement` (tags from `MARKDOWN_TAGS`: p,
  h3–h6, pre, code, blockquote, ul, ol, li, hr, em, strong, del, a, and
  table, thead, tbody, tr, th, td for GitHub-style tables) and
  `createTextNode`. The only attributes it sets are a link's `href` (checked
  again), fixed `rel="noopener noreferrer nofollow"` and `target="_blank"`,
  an ordered list's numeric `start`, and a table cell's `data-align`
  (`left`, `center` or `right`, which the stylesheet reads). A table has
  at most 64 columns, and a document at most 10,000 table cells in all
  (rows past the cap, and later tables, stay paragraphs); rows are split in
  linear time, never by a backtracking pattern, and a cell's mentions
  render like a paragraph's. No `innerHTML`, no
  `dangerouslySetInnerHTML`-style sink, no inline style.
- Raw HTML is not a construct: `<script>`, `<img onerror>`, comments and
  HTML blocks are text.
- Links (`[text](url)`, `<url>`, `<email>`, bare `http(s)://` URLs, images
  as links: never `<img>`) are clickable only for `http:`, `https:` and
  `mailto:` targets with no whitespace or control characters (`safeHref`);
  anything else (`javascript:`, `data:`, `vbscript:`, relative, fleet ids)
  is shown as its source text. Item links (`item.links`) use the same rule.
- Supported: ATX headings (rendered one level below the panel titles),
  paragraphs (a single newline stays a line break, `white-space: pre-line`),
  bullet and ordered lists (nested), block quotes, fenced code (unclosed runs
  to the end), thematic breaks, `*em*`/`_em_`, `**strong**`, `~~strike~~`,
  code spans, backslash escapes. Unclosed constructs stay text.
- Linear time: no backtracking regex, "openers bottom" bounds on the
  emphasis look-back, backtick runs indexed once, text kept as chunks, one
  scan per bare-URL run. Nesting is capped (8 block levels, 16 inline);
  deeper markers stay text. `markdown.test.ts` covers 64 KiB adversarial
  inputs and a scaling check.
- **Mentions** (`mentions.ts`): the daemon returns occurrences as UTF-8 byte
  offsets of the whole `@name` span; the client converts them to string
  indexes once (as `TextEncoder` counts them) and drops any occurrence that
  no longer reads as `@name` for its agent (the backend parser's boundary
  and trailing `.`/`-` rules). The parser keeps each text run's source
  position, so a typed mention node is emitted only for a run that exactly
  covers an occurrence. Mentions inside link text, code, link targets,
  autolinks, bare URLs and escapes stay plain text. The builder adds one
  tag for them, `span` with `class="mention"`, `data-agent` and `title`
  (each set only when the id and handle are well-formed), and as a text
  node the agent's current display name with its handle, "Display
  (@handle)", or the handle alone (`mentionLabel`, as `agentLabel` names
  agents elsewhere: a display name cannot pass for another agent). The
  label and the `title` show no sign-in token (`redactText`), and the label
  is redacted with its run in the post-parse pass. The chip
  is bidi-isolated (`.mention`, `unicode-bidi: isolate`), and the daemon
  refuses bidi controls in display names. It is a chip,
  not a link: there is no agent page yet. `markdown.test.ts` ("mentions
  render as typed nodes, never markup") covers hostile names and text,
  malformed and overlapping spans, stale spans, Unicode, CRLF, tabs, links,
  code, escapes and a linear-time check.

## Item detail panel

`#/b/<slug>[/projects]/i/<number>` opens `ItemPanel` over the board view
(clicking a card, Enter on a focused one, an inbox link, a related item's
link); Close, Escape or Back closes it. Opening it closes the inbox and
instructions panels. It shows the title, kind, status, priority, labels,
project/parent, owner and subscribers, the description, links, and the
activity feed (history with values and comments interleaved by time; see
"Activity history").

- It loads with `get_item` (by `<brd_id>#<n>`, then by id), its first
  comment and history pages and `get_board` (status names of both kinds).
  It listens to the board view's stream; events received while it loads are
  held and replayed onto it.
- **Reload after a gap.** A board reload (a stream `reset` or 410) means
  events were missed, so the panel reloads. It holds events until its
  `get_item` answers, and only then adopts a **new timeline**: the item as
  read, whatever its versions (a restored snapshot may be older and may
  reuse version and seq numbers), the comment count's sequence restarted,
  and both lists emptied (items, dedup keys, held live entries) and paged
  again from the start. An open editor keeps its draft. A reload answering
  `not_found` (deleted in the gap) takes the deleted path; one from another
  store id marks the controller `replaced` and the view mounts a fresh panel
  (`data-mount`). A reload failing otherwise keeps the old timeline (its
  lists stay live; a first page it interrupted is requested again) and
  shows a notice. `data-timeline` on the panel counts adopted reloads.
- **Events held during a read.** While a load or reload reads the item,
  board events are held (at most 2,000) and replayed on top of the read.
  More than that is never a silent drop: the held events are discarded and,
  once the read settles, the item is read again as a reload (a new
  timeline, lists paged again), the same recovery as a reset. The
  obligation stays until a read that started after the overflow succeeds:
  any read that fails meanwhile (the recovering one included) schedules a
  retry with backoff (1 s doubling to 30 s).
- **Live entries held before the first page.** Each list buffers up to 1,000
  live entries until its first page arrives. If the buffer overflows, the
  list drops the buffered entries and requests the first page again without a
  page token. After the first page loads, the list shows incoming entries as
  they arrive while older pages remain available.
- **A failed first load** shows "Could not load this item." (or "There is
  no item #n") with a Retry (`item-retry`). The error is the controller's
  `loadError`: any later successful load (Retry, or the board's reload)
  clears it and shows the item.
- **Reload pending.** While a reload's `get_item` is in flight
  (`data-reloading`, "Refreshing…"), nothing starts from the old timeline:
  no page request ("Load older", Retry are disabled and the
  controller ignores them), no re-pull, and no write (the controls are
  disabled; the controller refuses with `reload_pending`). A description
  save started then waits for the reload to settle: adopted, the user
  reviews the current text first; failed, the old timeline stands and the
  save is sent. Adopting a reload also starts a new request epoch, so a page
  or re-pull from the old timeline neither applies nor blocks the fresh
  first pages.
- **Writes and timelines.** A write's answer (owner, subscribers, comment,
  links, description) is applied locally only on the timeline it was sent
  in; after a reload, the snapshot and the stream say what the item is. The
  editor's base records its timeline: a save from an older one is not sent,
  and the panel shows the current text for review ("The board reloaded…");
  saving again sends it.
- **Status names** (both kinds, from `get_board`) are re-read on every load
  and reload and on every status event; only the latest answer applies.
- **Failed pages.** A failed comment or history page shows "Could not load
  the …" with a Retry (`comments-error`, `history-error`), never a
  Loading that does not end. "Load older" (`feed-more`, above the feed)
  pages older history and comments (tasks: 100 events / 50 comments;
  projects: 200 events / 100 comments; the project page's "Task Activity"
  list uses 200 and renders oldest to newest with "Load older" above).
- Rules (`store/item.ts`): the card applies by strictly newer version
  (`owner_active_at` by seq, see Owner activity); the description and links are versioned separately (events do not carry them:
  an `item_updated` naming them re-pulls `get_item`, adopted only when
  newer); the comment count by `seq`; comments are deduplicated by id in
  creation order, history by `seq`. The client always sends
  `newest_first: true` with no feature check (the UI ships with its
  daemon) and pages backward to older items while rendering oldest to
  newest (chat order), so a live comment or event is held until the first
  page lands and inserts at once thereafter.
  `item_deleted` closes the panel with a toast.
- Description edit: the editor starts from the held text and **that text's
  own version** (`editBase`), never the card's: an `item_updated` naming the
  description advances the card before the re-pull brings the text, and an
  `if_version` of the card's version would let an edit of old text overwrite
  the newer one. While the text is stale ("updating…", `data-stale`), Edit
  re-pulls first. `update_item { description, if_version }`. On
  `conflict/version_mismatch` the panel re-pulls; if the description did not
  change (another field did) it retries once, else it shows the newer text
  and keeps the draft; saving again replaces it.
- Links: add (kind, target, title) and remove with `update_item`
  `add_links`/`remove_links`, then a re-pull.
- Comments: `add_comment { kind: comment }`, live from `comment_added`.
  There is one kind of comment: no kind picker, and a
  `progress` note from an older client renders exactly like a comment (no
  label, no border; history says "commented").
- Priority (`item-priority`): a menu of the levels in
  Linear's order (No priority, Urgent, High, Medium, Low; a level this
  client does not know shows as "Unknown" until changed) with the level's
  `PriorityIcon`, editable like the owner picker: disabled while a write or
  a reload is pending, refusals worded like the other writes (a non-member
  gets the join prompt). `update_item { priority }` with one idempotency key
  per choice (`DraftKey`: a retry of the same choice replays its answer) and
  the displayed item's version as `if_version`. A conflict reads the item
  again before the panel accepts another pick. The
  e2e priority path checks it on the wire. The answer applies
  on its timeline and the live `item_updated` by the card's version rule;
  after a failure the row shows the item's priority.
- Pickers: owner (`set_owner`) and subscribers (`add_subscribers`,
  `remove_subscribers`) from `list_agents` (active agents; the owner is not
  offered as a subscriber), and Watch / Unsubscribe for the signed-in human (hidden
  when it owns the item). A `conflict/not_a_member` answer shows the join
  prompt (the board's and the panel's).
- **Owner activity** (`item-owner-active`, after the owner picker, shown when
  the card carries `owner_active_at`): "active now" or "active 3h ago"
  (`activeAgo`), the absolute time as its title. The panel's own 30-second
  clock re-reads it. Its value follows the owner liveness rules under "Store
  rules".
- **Owner guard** (phase 02,
  only when the manifest has `item.owner_guard`): the picker sends a plain
  `set_owner` first. A `conflict/already_owned` answer re-reads the item
  (`get_item`) and asks "Reassign from @x?" (a dialog in a `Portal` on the
  body, above the panel; `steal-confirm`, `data-from`,
  `data-release`, `data-again`) about the owner as read (the refusal's
  `owner` when the read fails). Yes resends with `steal: true`,
  `if_owner` (x's `{ id, name }`) and the `if_version` the question was asked for; a
  refusal of that (`owner_mismatch`, `version_mismatch`, `already_owned`)
  re-reads and asks again ("The item changed while you were deciding"), at
  most `MAX_STEAL_ASKS` (5) times before showing the conflict. Cancel or
  Escape (which does not close the panel) leaves the item unchanged and puts
  the picker back on the owner. An answer given across a reload is not sent:
  it asks again on the new timeline. Choosing "No owner" on someone else's
  item is a release and asks the same question (`set_owner` without `owner`,
  with `steal`). An item found unowned on the re-read is assigned with
  `if_owner: null`, without asking. The owner handing an item on gets no
  question (the daemon does not refuse it), and a drop on a column is a
  move, never a claim, so it asks nothing. Without the feature the refusal
  shows as a notice. Conflict notices read as prose (`conflictText`:
  `already owned by @name`, `the owner changed; it is owned by @name now`).

## Activity history

Phase 01 ("Contract decisions
(after plan review)" is the wire contract; its types are in `api/types.ts`:
`ItemChange`, the snapshots, `HandoffReason`, `ActivityParams`, the revision
results).

- **Feed** (`store/feed.ts`, `mergeFeed`): the item's history is the
  canonical feed. A comment comes from its `comment_added` entry; the
  separately loaded comment list only adds comments the loaded history does
  not carry yet (the signed-in agent's own comment from `add_comment`'s
  answer), deduplicated by comment id, so the optimistic entry is replaced by
  its event under the same key (`c:<id>`). Entries with a seq are in seq
  order, the store's total order (the order `item_history` returns): an
  event's `at` is not monotonic in seq under concurrent writes, so time never
  reorders them. An entry without a seq (a list-only comment) is placed by
  time, after the last sequenced entry whose `at` is at or before its
  `created_at` (several in one place by `(created_at, id)`). While the history is still paging (newest first), list comments older
  than its oldest loaded event (`min at`) are held back; with no history page in (loading
  or failed) the comments show alone. `item_counters` and `owner_activity`
  (liveness) are not shown, and neither is an `item_updated` whose `changes` are only a subscribers set
  (it echoes the `subscribers_changed` of the same change, which shows it
  once; the board activity panel leaves it out too). A
  reload empties both lists and so the feed. Unchanged entries keep their
  object across merges (`FeedCache`), so rows are not rebuilt.
- **Entries** (`history.ts`, `describeEvent`): values come from `changes`
  display snapshots (`item_updated`, and the status change of `item_moved`,
  `item_claimed` and `item_released`; statuses with their category, labels with their color,
  agents, projects and parents with number and title), so renamed or
  deleted things render as they were: status chips (`status-chip`,
  `data-category`), `labels +Bug −Feature` (`label-chip`, `data-sign`),
  `owner @a → @b (stolen)` (owner events: `previous_owner`, the card's
  owner and `reason`; a claim or release names both sides only when it
  came from someone else), `pull requests +owner/repo#n` (PR chips),
  `renamed from X to Y`, `moved from project #1 A to #2 B`,
  `set fleet.session to ses_b (was ses_a)` / `removed brief (was …)` (one
  row per field key), `status reclassified as review` (a category-only
  update),
  `description edited` with a `revision-toggle`. Events without `changes`
  (written before the phase) render as before (`changed labels`, a move with
  the current status names); null and absent sides both read as empty; a
  malformed or unknown change is skipped, never thrown.
- **Description diff**: the revision toggle reads `get_description_revision`
  on demand (never cached) and shows a small line diff against the previous
  revision (`diff.ts`: common prefix and suffix trimmed, an LCS over lines
  bounded at 4M cells, unchanged runs folded to two lines of context).
  `not_found` reads "This revision is no longer kept." The purge
  (`purge_description_revisions`, two steps; offered only to a board admin, and
  while the role is unknown (or the daemon has no `board.roles`) to the item's
  owner or any member, as in phase 01: `canPurgeRevisions`)
  follows the panel's write rules (refused while a reload is pending).
- **Board activity panel** (`activity-toggle` in the header when the
  manifest has the `activity` feature or method; same place as the inbox and
  instructions panels, closed by opening an item): `activity { board,
  kinds?, limit: 50, after? }`, newest first, "Older" (`activity-more`)
  pages with the keyset token. The kind filter (All, Hand-offs, Status,
  Edits, Comments, Subscribers; toggles, none = all) starts a new request
  epoch. Entries are newest first by seq (pages as the daemon orders them,
  live events inserted by seq), never by time. Live: events held while the first page loads, then every
  item-scoped event after its cursor that the filter admits is prepended
  once (by seq). A board reload reads it again and forgets the item names it
  learned (lookups in flight included), learning them again afterwards. Items named by events
  without a card (comments, deletions) resolve from cards the feed saw, else
  one `get_item` per id ("a deleted item" on `not_found`).

## Comment threads

the comment threads work, shown when the manifest has `comment.threads`
(ARCHITECTURE §3 "Comment threads": `reply_to`, `list_thread`,
`resolve_thread`, `reopen_thread`, the events `thread_resolved` and
`thread_reopened`). Without the feature the comments stay flat, with no
reply or resolve controls; an old comment (no `reply_to`) is a root.

- **Store** (`store/threads.ts`, held by the item store as `threads`;
  `item.test.ts` "comment threads", a critical contract): a reply is held
  under its root from every source (history and comment pages,
  `list_thread` pages, live `comment_added` with `reply_to` on the comment
  or the event, the signed-in agent's own answer), deduplicated by id, in
  creation order. A root's resolution is ordered by seq: an event by its
  seq, a page or a write's answer by its cursor's seq, applied only when
  newer than the held one's (a page read before a reopen never resolves
  again; the root as written, open, never reopens). A reload's new
  timeline empties it. `thread_resolved` and `thread_reopened` are history
  but not feed rows (`mergeFeed`); the board activity panel names them
  ("resolved a comment thread"), and a reply's row reads "replied to a
  comment".
- **Feed** (`views/threadRoot.tsx` in the item panel's chunk, with
  `styles/thread-root.css`; the card `views/Threads.tsx`, a lazy chunk,
  with `styles/threads.css`): a reply is never an entry of its own, so one
  whose root the feed does not hold yet (a reconnect's order) waits unseen
  until the root arrives. Each root is an entry in the root's place
  (`data-testid="comment"`, `data-thread`, `data-thread-root`,
  `data-resolved`, one `<li>` whatever it shows). A root with no replies,
  no resolution, no reply sending and a closed composer is a light row:
  the comment (`thread-root`) with Reply (`thread-reply-open`, which opens
  the composer) and Resolve thread (`thread-resolve`, the controller's
  `resolveThread`, no chunk needed) in its meta row. Any other thread is a
  card, loaded on demand (`Threads`, about 3.2 KB and its 0.9 KB
  stylesheet; the typical task open does not load it): the light row stays
  while it loads, focus in the row moves to the same place in the card
  (the comment, or the resolved line), and a failed load shows "Could not
  load the thread." with Retry (`lazy-error`, `lazy-retry`) under the
  light row. Once a thread shows its card it stays a card for the panel's
  life. The store, the events and `list_thread` are the panel's, so a
  reply or a resolution that arrives live loads the card. A card shows the
  root with its replies (`thread-reply`); more than three show the first,
  "N more replies" (`thread-more`) and the last. When neither the history
  nor the comment list is complete, the controller reads the thread's
  replies (`wantThread`, once per root and request epoch, with the thread
  reader, `store/threadReader.ts`, a lazy chunk loaded then). First it
  reads the comment list on from where the panel's own list stops (one
  batch of 20 pages of 100, its own cursor): each comment page carries
  every root's replies with `reply_to`, so one read serves all the shown
  roots, where a `list_thread` call reads one root (a long task's open went
  from one call per shown root, 99 on a 120-comment task, to one more
  comment page). These pages go to the threads only
  (`ItemStore.applyReplyPage`): the feed's comment list pages with the
  history and does not change, so no comment shows before its place. The
  last page completes every thread. Only when the comments left
  (the card's count) are more than that batch holds, or the list is still
  incomplete after it, does each root read its own thread with
  `list_thread` (one thread at a time, in batches of 20 pages (2,000
  replies); a thread still incomplete after a batch goes to the back of the
  queue for its next one, so every reply is read). A failed read (a comment
  page or a thread page) is read again after 5 s, unless the panel closed,
  a reload started or the thread is complete meanwhile. A page of the old
  epoch that settles after a reload applies nothing, and when roots were
  asked in the new epoch meanwhile the reader starts again for it, comment
  pages first (`item.test.ts`). One row object per root is kept by id, so a
  root whose entry moves from the comment list to its event keeps its card
  (focus and a composer's caret stay).
- **Replies** (`addReply`): in a card, the composer is a quiet trigger
  (`thread-reply-open`, "Leave a reply" and its key) that opens the lazy
  rich input in place (mentions, paste to attach; Ctrl/Cmd+Enter or Reply
  sends; Escape in an empty box closes it). The reply shows at once as
  pending (`thread-reply-pending`) and the box closes; the answer replaces
  it by id, and its event (before or after) adds no second one. When its own
  event comes first (the same thread, the signed-in agent, the same body, at
  a seq newer than any panel held at the send: every source moves that
  mark, a page by its cursor's seq, so an older reply of the same text that
  a `list_thread` or comment page brought never matches by its late event,
  and a failed send stays a refusal), the real reply takes the
  pending one's place at once, and the answer then changes nothing; a lost
  answer after that event is no refusal: the reply is posted, so the draft
  does not come back (`ThreadSet.posted`, `item.test.ts`). This holds also
  when a comment page (the thread reader's) brought the reply before its
  event; a reply already taken as one pending reply's own (by its event or
  its answer) never takes another's place, so a replayed event matches
  nothing. One reply
  per thread is in flight at a time (`ThreadUi.sending`), as the comment
  box posts one comment at a time (its `busy`): until the write settles,
  the trigger reads "Sending your reply…" (`aria-disabled`, it keeps the
  focus) and neither it nor `R` opens the box. So a refusal always gets
  its text back: it removes the pending reply (no ghost), shows "Could
  not reply: …" and reopens the box with the text and files. One
  idempotency key per draft (`DraftKey`): a retry of the same text after a
  lost answer reuses it, and a send settles only its own key
  (`settle(key)`, `draftKey.test.ts`). A thread's draft, files, key, open
  box and expansion are kept for the page's life by account, store, item
  and root (`keptThreadUi`, as `waitingState.ts` keeps the waiting reply),
  so a rebuilt feed entry, a task switch or a panel close never drops a
  draft: when the task opens again, the thread shows its draft in its open
  composer, and a retry reuses the unsettled key. Another thread, item,
  store or identity never sees it. A reply in flight when the panel closes
  settles into the kept draft (the close aborts the request, so its text
  comes back, and a resend of the same text replays the key). When the
  reply was posted all the same (its event came first) or its answer came
  before the close, the files that did not land before the close (not
  sent, cut off, or refused before it) stay owed to that reply
  (`ThreadUi.owed`, which counts as a draft), each with the idempotency
  key of its first upload (`UploadFile.key`, the `X-Board-Idempotency-Key`
  header): the thread's next panel shows its card and sends them again
  (one file at a time) with those keys, so the daemon replays an upload
  that landed, or that commits only later (the close cut off its answer,
  not its commit), and the reply never holds a file twice; two files of
  the same name and size stay two files. A replayed answer is read again
  by id (`fetchAttachment`), since the file may be removed since then. A
  failure on that panel says "Posted the reply. …". Each panel
  decides the card again, and a panel that closes forgets its threads that
  hold nothing (so their expansion starts again too). Because text drafts are kept, a move, a close
  or a session switch asks only while files are uploading or owed on the open item (Discard drops them); a reload or closing the tab warns
  (`registerDraft("a reply", …, "unload")`, see "Unsaved drafts"). The
  comment box still asks, because it does not keep its draft.
  Linear lets the next reply start while one sends; here the box waits,
  so no draft is lost and no retry gets a new key.
- **Resolve and reopen** (`resolveThread`, `reopenThread`): "Resolve
  thread" on a root, "Resolve with this reply" on a reply (`answer`),
  "Reopen" on an expanded resolved thread. Not optimistic: the thread
  changes with its event, by seq, so a resolve the daemon treats as a
  no-op (resolved meanwhile by someone else) shows that resolution, not
  the stale page's. A resolved thread is one line (`thread-resolved-line`:
  resolved, by whom, the root's first line, plain and redacted:
  `resolvedExcerpt` (`views/threadExcerpt.ts`, in the card's chunk) takes
  the first text of `parseMarkdown`, the renderer's parse, which redacts
  the source before it reads markup and again across each inline run, so
  no emphasis, code, quote, list or line break can split a token out of
  reach; it then masks any `bat_` part and any run of 32 or more base32
  characters that is left; `markdown.test.ts`, a security boundary) with the
  answer reply kept in view (`thread-answer`); the line expands to the
  whole thread. Its text and `aria-expanded` name it (no `aria-label`).
  Reply, Resolve, Reopen and "Resolve with this reply" follow the
  panel's membership (`ThreadEnv.mayWrite`), as restoring a revision
  does. A refusal after a membership change still shows the join notice.
- **Focus** (docs/design/interaction.md, "The stream never steals
  focus"; PR #132 gate): busy controls use `busy` (`aria-disabled`),
  never `disabled`, so they keep the focus. A thread resolved while its
  composer is open, or while the focus is in it (not on the control that
  resolved it), stays open with its line on top until the composer closes
  (the focus then goes to the line) or the focus leaves it. When a swap
  removes the focused control, the focus goes to its counterpart: after
  Resolve, the resolved line; after Reopen, Resolve thread; a reply, the
  same reply; else the line or the comment. "N more replies" moves the
  focus to the first reply it shows.
- **Keyboard**: `R` (`comment.reply`, scope `panel`) replies to the
  focused comment: focus on a root (a light row's too), a reply or a
  control of its card opens that thread's composer and focuses it (a light
  row loads the card first). Roots and replies take focus
  (`tabindex="0"`, named "Comment by @x", "Reply by @x").

## Pull-request references

Tasks carry `pull_requests` (ARCHITECTURE §3 "Pull-request references":
canonical lowercase `owner/repo#123`, sorted, absent when empty; projects
carry none). Everything below is shown only when the manifest has the
`task.pull_requests` feature, except the card chips, which appear whenever a
card carries references.

- **Parser** (`pullRequests.ts`): the server's rules, client side. A
  reference is `owner/repo#123` or `https://github.com/owner/repo/pull/123`
  (optional trailing path, query or fragment; `https` and `github.com` only,
  any case); owner 1–39 letters, digits and single inner hyphens, repo 1–100
  letters, digits, `.`, `_`, `-` (not `.`/`..`), number 1 to 2^31−1 (leading
  zeros allowed); no whitespace or control characters. Owner and repo are
  lowercased. `pullRequests.test.ts` runs the server's own valid and invalid
  cases. The server stays the authority: the client parses only to link and
  to filter, never to refuse a write.
- **Chips** (`PrChip`): a parsed reference is a link to
  `https://github.com/<owner>/<repo>/pull/<n>`, **built from the parsed
  parts**, never from the raw string, with `target="_blank"` and
  `rel="noopener noreferrer nofollow"`; a string that does not parse is
  text. Cards show the first reference and `+N` for the rest (`CardPrs`, in
  the card's fixed-height top row, too narrow for two full references; the
  chip truncates from the start so `repo#number` stays visible, and `+N`'s
  title lists the rest). A chip click opens the PR, not the panel, and never
  starts a drag.
- **Panel** (`PullRequestsSection`, tasks only, above Properties): plain
  reference links with a pull request icon and a contextual ×
  (`remove_pull_requests` of the canonical string). The add form takes
  either form, **sent as typed** (trimmed) in
  `add_pull_requests`. Both are `update_item` with `if_version` (the card's
  version: references are card fields); on `conflict/version_mismatch` the
  controller re-pulls and retries once (set semantics; a removal already
  gone is done), never across a reload. The server's `invalid_request`
  message shows inline (`pr-invalid`) and keeps the draft. They follow the
  panel's write rules: disabled and refused (`reload_pending`) while a
  reload's read is pending; an answer from an older timeline is not applied.
  Live changes arrive as `item_updated { fields: [pull_requests] }` with the
  full card, which applies by version (no re-pull: not text).
- **Filter** (task view): a text input in the filter bar. `owner/repo#123`
  (or its URL) narrows to tasks carrying it, `owner/repo` to tasks with any
  reference in that repository (whole name: `acme/api` is not
  `acme/api-docs`), case-insensitive, over the loaded cards like the label
  filter (`filters.ts`, combined with the label and project filters).
  Invalid text is marked `aria-invalid` and filters nothing. Not in the URL;
  "Clear filters" clears it.
- **Find PR** (left navigation) requires the `task.pull_requests` feature
  and the `find_items` method. It calls `find_items` with `pull_request`
  (input containing `#` or `://`) or `repo` across accessible boards.
  More loads the next page (50 results per page). Each result shows
  the status glyph and name, then `board#n` and the task title. The menu
  reads the slug and status details from `get_board` once per board.
  Selecting a result opens its detail panel on its board. The menu shows
  the daemon's error message for invalid input. Only the latest
  search results apply.

## Task dependencies

Phase 04 (gap B3; ARCHITECTURE
§3 "Ordering, parents and dependencies"). Tasks only; no manifest gate (the
UI ships with its daemon).

- **Card badge** (`BlockedBadge`, first in the card's meta row): "blocked by
  N" when the card's `open_deps > 0` (`blocked-badge`, `data-open-deps`,
  `aria-label="Blocked by N open dependencies"`; the card's own label names
  the block too), nothing when it is 0 or absent. Cards follow
  `item_updated { fields: [open_deps] }` by version like any card change.
- **Panel** (`DependenciesSection`, in the right column, loaded when the task
  has a dependency or a dependent, or on Add dependency): `detail.dependencies`
  from `get_item` appear under Blocked by and Blocks. Each row links to the
  task by title with a status glyph. Cross-board rows use the display name
  when the page already knows it and the slug otherwise. The first five
  blockers show open tasks first. The list is detail-only
  (`store/item.ts`): an `item_updated` naming `dependencies`, `open_deps` or
  `dep_count` marks it stale and the controller re-pulls `get_item` (a
  dependency reaching done changes only the counters). A dependency renamed
  or moved between open statuses never changes this task's version, so the
  rows are ordered apart from it: they are adopted from any `get_item` whose
  cursor seq (and version) is no older than the read they came from, and an
  event about a listed dependency (`item_updated`, `item_moved`,
  `item_claimed`, `item_released`, `item_deleted`) re-reads the item, one
  read at a time (a burst coalesces into one trailing read). An event about
  an unlisted item while a re-read is in flight, and a dependency the item's
  own `item_updated` added, is remembered (at most 64 ids; past that, one
  more read is owed); when the read lands, any of them it lists that was
  touched since it started owes one follow-up read. The input takes `#12` or `12`
  (`dependencyRef`), sent as `"<board-slug>#12"` in `add_dependencies`; ×
  sends the task id in `remove_dependencies`; both `update_item` without
  `if_version` (set semantics), then a re-pull. Refusals read inline
  (`dep-invalid`, draft kept): a self-edge, a `conflict/dependency_cycle`
  ("#12 already depends on this task …"), `not_found`, the daemon's
  `invalid_request` message; anything else is the panel's notice. The
  panel's write rules apply (disabled and refused while a reload is pending).
- **History** (`history.ts`): a `{field: "dependencies"}` change is one row
  per task from its snapshots, "added dependency #12 Title" / "removed
  dependency #12 Title" (a deleted dependency's removal arrives on the
  dependent's counter update); an `item_updated` naming only the counters
  reads "blocked by N open dependencies" or "all dependencies done".
- The inbox names the `deps_cleared` topic "Unblocked".
- **Across boards** (manifest feature `task.cross_board_dependencies`;
  Linear's "blocked by" an issue of another team). A dependency may be any
  task on any board; adding or removing one edits this task, so it needs
  membership of this board only. The picker (`dep-open` in the heading
  shows it; `dep-input`, the shared
  `ItemPicker`) searches by title across boards, this
  board's matches first, and also takes `ops#12` (`dependencyRef` returns
  the ref with its board); a bare number is on this board. Other boards'
  slugs come from `list_boards`, read once per panel. Without the feature
  another board's matches are not offered and its typed ref is refused
  locally ("Dependencies must be tasks on this board."). Rows (`data-ref`: `#12` or `ops#12`) name another
  board's task `ops#12`, from the row's `board { id, slug }`, link to its
  panel there (`#/b/ops/i/12`) and read done or open (that board's
  statuses are not loaded). Its own changes never reach this board's
  stream (its completion does, as this task's counter update, which
  re-reads the rows), so **cross-board rows refresh by re-reading**: while
  the panel holds any dependency or dependent row on another board
  (`ItemStore.hasCrossBoardRows`), `ItemController.refreshCrossBoard`
  re-reads the item on the panel's 30 s clock while the page is visible,
  and when the window regains focus or visibility. It is the dependency
  re-read (one in flight, a burst coalesced into one trailing read),
  skipped while a reload is pending and after the panel closes; no other
  board's stream is subscribed. A rename or status change there shows
  within 30 s.
- **Blocks** (`item-blocks`, `blocks-entry`, `blocks-link`; shown only when
  the task blocks any, as in Linear): `detail.dependents`, the tasks that
  depend on this one on any board, same rows without ×. They are held
  with the dependency rows under the same rule (`store/item.ts`); this
  task's own `item_updated { fields: [dependents] }` (an edge to it added
  or removed, version +1) re-pulls, and an event about a listed dependent
  on this board re-reads like one about a dependency.
- **History**: the `{field: "dependents"}` change reads "web#5 Title now
  depends on this" / "#5 Title no longer depends on this", one row per
  task; a snapshot's `board` (present only for another board) prefixes its
  slug, as recorded, and the link goes to that board by id. A dependency
  on another board reads "added dependency ops#12 Title".
## Attachments

Phase 13; shown only when
the manifest has the `attachments` feature (types in `api/types.ts`:
`Attachment`, `UploadMeta`, `ManifestLimits`).

- **Transport** (`client.ts`): `uploadAttachment(meta, blob)` is
  `PUT /api/v1/attachments` with the raw bytes, the bearer and protocol
  headers, `X-Board-Item`, `X-Board-Comment` (optional),
  `X-Board-Attachment-Name` (`encodeURIComponent`), `Content-Type` from the
  file when it has one, and a fresh `X-Board-Idempotency-Key` per upload.
  For `.csv` uploads, `attachmentUpload.ts` sends `text/csv` if the browser
  reports no type, `text/plain`, `application/octet-stream` or
  `application/vnd.ms-excel`. Explicit metadata wins. The daemon checks
  the bytes as usual. A file over the manifest's `limits.attachment_max_bytes` is refused before a
  byte is sent, with the daemon's own `invalid_request`/`too_large` shape
  (the daemon answers 413 the same way), so one message covers both.
  `downloadAttachment(id)` is `GET /api/v1/attachments/<id>/content` with
  the bearer header and returns a Blob. **Never a token in a URL**, and no
  attachment URL is ever put in an `<a href>` or `<img src>`.
- **Download** uses a temporary hidden `<a download="name">` on an object
  URL. `Attachments.tsx` passes `Content-Disposition` from the response
  reader callback to the lazy `saveBlob` helper. The helper uses the daemon's
  validated leaf or `attachment` if the header is missing or invalid. It
  redacts the filename before the link enters the DOM. The client clicks
  and removes the link and revokes the object URL on the next task.
- **Preview** (`AttachmentPreview.tsx`, a lazy chunk): a
  click on an attachment's name in the section or on a comment's chip
  opens a split preview beside the task (`attachment-preview`). The task
  keeps the full list. Only files opened by the viewer or a link become tabs.
  The task stays editable. Tab moves freely between the two panes. The kind
  is judged by the stored `content_type` and the response's, never the
  name (`previewKind`): the raster allowlist (`image/png`, `image/jpeg`,
  `image/gif`, `image/webp`) as an `<img>` from a `blob:` URL, fitted to
  the body, but only once `store/imageInfo.ts` has read the canvas and
  frame count from the header and found them within the decode budget
  (`MAX_IMAGE_PIXELS` 25 MP and `MAX_IMAGE_SIDE` 16,384 px
  per frame, `MAX_ANIMATION_PIXELS` 250 MP across the frames). The
  readers size an image as a decoder would: a GIF frame's offset grows
  the canvas, an APNG counts the larger of `acTL` and its `fcTL` chunks,
  and a GIF byte between blocks or a JPEG marker that is no segment (a
  stuffed `FF 00`, a reserved marker) refuses the preview instead of being
  skipped. An unreadable header or one past the budget says why and
  offers the download), with Full size / Fit in the header (a click on the image
  toggles it too); `text/markdown` through the sanitising
  renderer, with a Copy button on code blocks; `application/json`
  pretty-printed when the whole file parses and the result stays within
  1 MB and 64 levels (the printer counts its output as it builds it and
  stops at the cap, so a file built to expand shows as it is); `text/plain`,
  CSV source and `text/x-log` as a text node in monospace. See the isolated report exception
  below. Other types offer Download. Text keeps the first 256 KB, and reads
  1 KB more so a token across the cut is read whole: the text read is
  redacted in both readings, then its last 768 characters are withheld
  (the longest form the scanner accepts, percent-encoded with a break, is
  about 663), the cut comes before any construct that the read's end leaves
  unfinished after the decode steps (the decoder's readers say where they
  ran out of input, `View.unfinished`; a construct that a later step builds
  on an unfinished one is cut too, by reading the text again before it, at
  most once per step, and a text still unfinished after that shows
  nothing), and it also comes before any token that the read ends inside
  (`openToken`, `views/previewCut.ts`: the redactor itself decides, on the
  text's tail with a probe for each length of missing body after it, in a
  window whose start and end each reading takes from its own view, so the
  cut never shows part of what it would hide, however long the invisible
  runs or the indentation are), so a token that the read itself cuts is
  never shown, not even in part. The text
  is redacted as it was read, and the cut comes before any token that the
  read ends inside both as the read reads it (mapped into the redacted
  text) and as the redacted text reads it; the earlier cut wins. Markdown
  line endings are unified to LF after the redaction, and Markdown
  is cut right after the last blank line before that point, so no paragraph
  is cut in two: a construct that markup makes (a link, a code span,
  emphasis) never crosses a blank line, so one that would cross the cut,
  and a token that it splits and that only the rendered text holds whole,
  is left out whole (PR #106 re-check, PR #127 re-check). Line endings are
  unified to LF first, so a blank line is two LFs with only spaces or tabs
  between, and a CRLF (in a link title, say) is never one (PR #127 re-check
  2). With no blank line before that point, nothing is shown; "Show all"
  renders it whole
  (`readHead` in the lazy preview cancels the stream once it has them;
  the browser may already hold one more network chunk, about 1 MB at most,
  but no more is read) and says so, with "Show all" up to 2 MB. Actions: View raw (markdown and JSON),
  Copy link, Download, Close all tabs. Hover, focus or press File information
  for the name, type, size, uploader, date and position among open tabs.
  The tab shows the redacted leaf `name`. Its title and accessible name
  show the full redacted path when available, or the redacted name.
  Tabs use IDs, so equal names can open separate tabs.
  On a tab, ← and → cycle through the strip. Home and End select the first
  and last tabs. Delete or the tab's close button closes one file. Closing
  the selected tab selects its right neighbor, or the left one at the end.
  Closing the last tab or pressing Esc closes the preview and returns focus
  to the opener. Editors and overlays handle Esc first. The address shows the
  open file (`…/i/<n>/a/<att_…>`, `withAttachment`), so a copied link or a
  reload reopens it, even for an attachment beyond the loaded pages (read
  alone with `get_attachment`); following another attachment's address on
  the same item switches the preview. The object URL is revoked and the fetch aborted when
  the preview closes or changes tabs. Switching tasks clears the tabs.
  Drag the divider or focus it and use the arrow keys (16 px per step).
  Home and End set the limits. Enter or a double-click resets the size.
  The preview spans 360–960 px and leaves at least 480 px for the task.
  Below 900 px of available width it sits under the task. Only the wide
  width is saved locally, in `fleet-board.attachment-preview-width`.
- **CSV preview.** `AttachmentPreview` loads `CsvPreview` and its own
  `csv-preview.css` only for a complete read when both MIME types are
  `text/csv` (ignore parameters). A cut shows Source with Show all or
  Download. Do not parse it or fetch more bytes automatically.
  `csv.ts` reads comma-separated UTF-8 text with an optional BOM, double
  quotes, doubled quotes, multiline fields and LF, CRLF or CR endings.
  It skips blank lines, not empty fields. Empty input, invalid quotes,
  unequal widths or more than 10,000 rows, 100,000 cells or 256 columns
  show the reason and Source. Count the header in all limits.
  The first row stays visible as a header if it contains an ASCII letter
  and a later field is empty, numeric, boolean or starts with an ISO date.
  Otherwise all rows scroll. Table keeps file order and mounts only the
  visible rows plus six on each side. Source shows full values. Each tab
  keeps its view and scroll position. Switching views resets the position.
  With focus in Table, Ctrl+F or Cmd+F focuses Find in CSV. Two characters
  start a case-insensitive search. Find counts matching cells, not occurrences.
  Enter and Shift+Enter move between cells, with wrap. The active cell marks
  all matches up to 100. Above that, only the cell is highlighted to bound
  the number of DOM nodes. Escape clears the query first. With an empty
  field it closes the preview and returns focus to the opener.
  Check the whole file before showing any row. Repeat the check when
  redaction refreshes. If it changes the source or a decoded field, disable
  Table and show the reason and redacted Source. Do the same for board
  tokens across trimmed cell and row boundaries. Do not apply URL rules
  across fields. If the check fails, show Source. Redact Find excerpts
  after clipping. Show text nodes only. Native copy keeps literal formulas.
  A spreadsheet can evaluate them on paste.
- **Section** (`AttachmentsSection`, below Links; `attachments-section`,
  `data-count`): all files on the item and its comments, in upload order
  within each folder (`list_attachments`, 100 a page, "More attachments"): the name
  (opens the preview), Download, size in binary units, stored type, `@uploader`, time, "on a
  comment". Upload by Attach files (a multiple file picker) or by dropping
  files on the section (`.over` while dragging); a file dropped elsewhere on
  the panel is ignored rather than opened in place of the board. Files go
  one after another; a failure does not stop the rest, and the notice names
  what attached and why each other one did not (`uploadSummary`: too large
  with the limit, the board quota used up, 20 per comment). Remove (×) is
  offered to the uploader, the item's owner and a board admin
  (`canRemoveAttachment`, the panel's `admin` from `board.roles`); the
  daemon's `forbidden/attachment_removal` stays the final word.
  The panel's write rules apply: disabled and refused while a reload's read
  is pending, an answer applied only on the timeline it was sent in.
- **Folders and search**: Uploads send one raw `name`, not a separate
  `path`. The picker and drop send file names, not local paths. The daemon
  returns the leaf in `name`. With `attachment.paths` in the manifest,
  use `path ?? name` for search, comment chips and tab titles. Only
  `path` can supply folders. It includes the leaf and uses `/` between
  segments. Flat files and deleted placeholders omit `path`. Without
  the feature, ignore `path`. Never split `name`, even if it contains `/`.
  One folder or multiple files load the tree and `Search attachments`.
  Folders precede files. Up and Down move through visible rows. Home and
  End move to the first and last rows. Right expands or enters a folder.
  Left collapses it or moves to its parent. Enter toggles a folder or opens
  a file in the same preview as the flat list. Tab reaches file actions.
  Search matches part of the full redacted path without regard to case.
  The tree expands matching paths and reads one metadata page at a time.
  At 1,000 loaded files, automatic paging stops. Use More attachments to continue.
  A failure keeps partial matches and offers Retry. Only a complete list
  can show `No matching attachments`. Clear returns to the manual expansion.
  After editors and overlays, Escape closes the preview before it clears
  the search. Escape in the empty field moves focus to the tree. Only a
  subsequent Escape closes the item panel.
- **Comments**: each comment shows its attachments as chips (a click
  opens a preview tab). The comment form's Attach picks up to 20 files, shown as
  removable chips; Post adds the comment first, then uploads each file with
  `X-Board-Comment`, and reports which did not attach.
- **Reconciliation** (`store/attachments.ts`, `item.ts`): attachments never
  change, so the set is keyed by id and fed by `list_attachments` pages,
  the `attachments` of every comment read (comment pages and the comment of
  each `comment_added` history entry), the panel's own uploads and the
  events. A removal (its event or the panel's own delete) leaves a
  tombstone: a page or comment read from before it never restores the
  attachment. `attachment_added` events from history pages are not used to
  add (a later page may remove it). The count (`attachment_count`, the
  item's own plus its comments') applies by seq, on the card (the board's
  counter map) and in the panel. A reload empties the set and its
  tombstones and requests the first page. Open tabs keep the file name
  and type. The preview checks each missing ID with `get_attachment`.
  A removal event or a `not_found` response closes that tab. A failed
  connection does not. Only current metadata enables the viewer and actions.
- **Activity**: `attachment_added`/`_removed` read "attached report.pdf
  (to a comment)" / "removed the attachment report.pdf" with a `file-chip`
  part, in the panel feed and the board activity panel, whose Files filter
  (`attachments` kind) is offered only with the feature.
- **Card**: a paperclip count (`data-attachments`) when `attachment_count`
  is above 0.

### Isolated HTML reports

`views/report.ts` and `store/attachmentPreview.ts` load only with
`AttachmentPreview.tsx`. Keep them out of the task and board entry. The
preview passes its capped reader to `downloadAttachment`. The client
authenticates the request and handles errors before it calls the reader.
**Check for HTML** reads a generic binary
attachment through the authenticated client, up to the declared size plus
one byte. A plain text candidate uses its existing Blob. Check the MIME
essence and exact length. Require UTF-8 without NUL, at most 262,144 bytes,
and a leading HTML doctype or `html` tag. Never infer HTML from a name.
If a plain text file fails the format or markup checks or the reference
table is unavailable, use its normal redacted text preview, including
the size limit and **Show all**. For a binary file, ask for a page
reload if the table is unavailable.

Wait for the entity table. Scan source with `redactShown`. The fixed shell
in `crates/board-http/src/attachment-viewer.html` uses `DOMParser` to read
a complete document with scripts off, as in the guest. For a quirks-mode
document, require the same tree in standards mode. Check the original tree.
Resolve destinations against the shell URL. Check the URL and its first
percent decoding. Permit HTTP, HTTPS and fragments for navigation.
In the board, check bounded text, attribute and URL groups separately
and joined. Never insert the results into the board DOM.
For images, accept literal base64 PNG, JPEG, GIF and WebP data URLs in
markup and CSS. Apply `imageInfo` and `imageBudgetProblem` before display.
Use checked Source and Download for embedded fonts, audio, video,
unsupported image formats and unsupported CSS URL syntax.
Show Source only after both checks pass. Otherwise use a fixed notice.
The shell checks up to 262,144 nodes and 262,144 attributes. This allows
large tables within the file limit. For unsupported markup or a depth
greater than 128, show checked source instead of rendering. If a limit
stops the checks, withhold Source. Offer Retry only for temporary failures.
Keep Download original with a redacted name. Copy link uses the redacted
board URL. Neither action reads the guest. Keep the Markdown renderer unchanged.

The credential scan reads text in document order. Author CSS can reorder
or join text in the rendered view, so the scan does not cover text that
only appears after layout.
The credential scan reads the text of the report and two default views of
it (as loaded, and with disclosure content shown). Author CSS, combined
disclosure states and the browser's own widgets can place text next to
other text in ways the scan does not follow, so the scan does not cover
text that only appears after such layout or state changes. The report
shows only text its author wrote; the frame holds no token.
The board cannot scan generated pixels or
control native guest copies.

Each render uses a fresh shell, random challenge and private channel. Send
only the challenge with `*`. Bind the port to that shell and close it on
failure, replacement or disposal. Author CSS works without scripts.
Never change a live sandbox. The guest has no
message API. See ARCHITECTURE §§8.2 and 9 for the boundary and limits.

Production reports stay static. The guest has an empty sandbox attribute.
Only the fixed shell has a script grant for the private channel. Chromium
sent WebRTC UDP packets from the interactive test guest. Script support
requires stronger isolation and a probe with zero UDP arrivals.
Run the report cases in `security.spec.ts`, `attachments.spec.ts` and
`token-link.spec.ts`. Count browser requests, daemon ingress and loopback HTTP, TCP and
ICE traffic. Check the exact CSP failures for each mode separately. Count
responses, unknown failures and pending requests as possible egress.
Reject all guest traffic. Build once with `cargo build -p boardd`.
Debug and release daemons always serve the static guest. Only the Playwright
test reads `BOARD_REPORT_PROBE`. From `e2e`, run
`BOARD_REPORT_PROBE=1 BOARDD_BIN=../target/debug/boardd npx playwright test tests/security.spec.ts -g 'opaque guest and zero network'`.
For the static case, omit `BOARD_REPORT_PROBE`. CI runs only the static case.
Rerun the probe manually after Chromium or Playwright upgrades and after
changes to the report shell or its CSP. Only the opt-in Playwright
proxy changes the guest sandbox on the test page's first shell request.
It makes no extra network call. Only the enforced response adds
`Connection-Allowlist: ()`. Require a local offer in both runs. The control
proves the observer works: require one ICE server, a STUN binding request,
a host candidate, completed gathering and the final candidate event.
With the header, Chromium 158.0.8127.18 stayed in `gathering` with zero
candidate events for at least 50 seconds. Require an empty ICE server list.
Allow only host candidates because ICE runs no connectivity checks without
a remote description. Loopback listeners cannot detect local network mDNS
traffic. After five seconds, record `gathering` (incomplete,
no final event) or `complete` (final event required). Reject `new`.
Require zero guest traffic at the fresh loopback listeners and in the
browser through frame detachment.
Production scripts require separate owner review and reliable refusal on unsupported browsers.
Also check DNS and speculative loads in a controlled
network. A passing HTTP test alone does not prove zero packets.
Measure the daemon HTML separately with `scripts/ui-size.mjs`. It is not
part of the UI budget. Do not change the first-load or task-open limits.

## Task relations

Phase 16 (maintainer request):
"Duplicates X", "Is duplicated by X" and "Is related to X" between tasks,
possibly on other boards. Everything below needs the manifest's
`item.relations`, except the card chip and the hidden column, which follow
what the cards and statuses carry.

- **Card chip** (`DuplicateChip` in `Card.tsx`, entry): "Duplicate of #7"
  (`duplicate-chip`, `data-of`) from the card's `duplicate_of`, or
  "Duplicate of ops#7" across boards (`views/boardSlugs.ts`: one
  `get_board` per other board, its id until it answers). It is a link to the
  canonical task's panel, on its board; a click follows it, never opening
  or dragging the card. The card's label names it too. Links to another
  board's task (the chip, the panel's relations, activity) address that
  board by its id, which survives a rename; the board view then shows its
  current slug. The slug read once is only the displayed name.
- **The Duplicate column** (a status with `role: "duplicate"`, found by role,
  never by name) is hidden while its authoritative total
  (`BoardStore.hidesColumn`: the snapshot's total adjusted by events, never
  an optimistic move's overlay) is 0, whatever the filters. Hidden, it is
  no drop target: the pointer's targets are the rendered columns and the
  keyboard's the shown list. The status catalog (the panel's names) stays
  complete. The first mark on a board creates the status (a
  `status_created`), which reloads the board like any status event. A drop
  into it is refused (`mark_duplicate_required`) unless the task already
  duplicates something; the toast points to the panel's action. A drag that
  reopens a former duplicate toasts "slug#12 is no longer a duplicate of #7"
  from the answer's `cleared_relation`, adding "Dependencies moved to #7 were
  not moved back." when its marks moved edges (`BoardController.onMoved`;
  the panel applies the answer too).
- **Panel** (`Relations.tsx`, lazy, tasks only; `relations-section`):
  "Duplicate of", "Duplicates" and "Related" share the task reference
  rows used by Parent and dependencies. The title links to the task, with
  a status glyph and cross-board identity when known. Hover or keyboard
  focus loads a preview of the already loaded reference, title and status.
  Related rows have a contextual ×
  (`rel-remove`, `unrelate_items`). "Relate…" (`relate-open` in the heading
  shows the form; `relate-input`, `relate-add`;
  the shared `ItemPicker`: a title search, or a typed reference; a pick
  relates at once) takes `#12`, `12` or `board#12` (`parseTask`, sent as
  `<board-slug>#12`), `relate_items`, then a re-read for the other task's
  title. **"Mark as duplicate of…"** (`mark-duplicate` opens `mark-form`):
  the same picker (`mark-input`; a pick only fills it, since marking closes
  the task and "Mark duplicate" confirms), "Move dependents to the canonical task"
  (`mark-repoint`, `repoint_deps`), and `mark_duplicate` with `if_owner`
  (the owner as shown, null when unowned), so a claim meanwhile is refused
  rather than released unseen. A done mark says what happened (`mark-done`:
  subscribed, not subscribed and why, dependents moved or left). Refusals
  read inline (`mark-invalid`, `relate-invalid`; drafts kept): self (also
  checked locally), a chain (`duplicate_chain`: names the canonical and
  offers `mark-retry` with it), the move policy (`owner_only`), an owner
  changed meanwhile (`owner_mismatch`), the limits (`too_many_relations`),
  a cross-board repoint without `task.cross_board_dependencies`
  (checked locally by `repointRefusal`, and the daemon's `invalid_request`;
  with the feature the dependents move to the other board's task), `not_found`, and `not_a_member` of the other board
  (on relate, mark and unrelate alike: that refusal never marks this board
  as not joined). The panel's write rules apply.
- **Store** (`store/item.ts`, decision 19): the lists advance on every
  `relations_changed`, every `ItemChange::Relations` (the duplicate's own
  move or release), every `cleared_relation` and every accepted write's
  answer. Each relation (the canonical slot, each duplicate, each related
  task) keeps the seq of the newest source that set or removed it; a source
  no newer leaves it alone, and a `get_item` is adopted only when its cursor
  seq is no older than every one of those marks and the lists, so a delayed
  read never restores a removed relation. A write's answer does not make the
  lists complete as of its seq (earlier events about other relations still
  apply), and one no newer than the lists (a delayed reply landing after a
  read or event at or past its seq) changes nothing. A reload adopts its read whatever, and the marks start over. An
  event about a listed related task on this board (renamed, moved, deleted)
  re-reads the item, coalesced with the dependency re-reads. The board store
  takes the card from `relations_changed` by version (a re-point, a deleted
  canonical) as from any card event; `cardOf` drops the detail's
  `relations`.
- **History** (`history.ts`): "marked it as a duplicate of #7 Title", "no
  longer a duplicate of #7 Title", "marked #12 Title as a duplicate of it",
  "#12 Title is no longer a duplicate of it", "related it to ops#9 Title",
  "unrelated it from #9 Title", "moved the dependents #3 to the canonical
  task", with the reason of a derived change ("(the duplicate was
  reopened)", "(re-pointed: …)", "(the other task was deleted)"); a mark's
  move reads "moved it Todo → Duplicate (marked as a duplicate)" and its
  release names the owner change "(marked as a duplicate)". Item parts carry
  their board, so a link to another board's task goes there. The activity
  panel's **Relations** filter (`relations` kind, with the feature) admits
  `relations_changed` and the moves and releases of a mark.
- **Inbox**: the `duplicate` topic reads "Duplicate".

## Moving a task to another board

Phase 17, gated on the manifest feature `item.move_board`;
the contract is `move_item_board` in `docs/ARCHITECTURE.md`.
It follows Linear's "Move to team…": the task keeps its id, history,
comments, files, dependencies and relations, takes the target board's next
number, and its old `board#n` keeps opening it.

- **The dialog** (`MoveBoardDialog`, a lazy chunk): "Move to board…" in the
  item panel's header (tasks only; a header button reached by Tab, with no
  single-key shortcut). It is built from the kit (`src/ui/`): ConfirmDialog's
  scrim and surface (`ui-scrim`, `ui-dialog`, placed wider and centred by
  `.move-board-dialog`), `Select` for the board, status and project (the
  app's menu, type-to-filter, rows carrying the option value as
  `data-row-id`), `TextArea` for the message, `Notice` for failures and
  `Button` for every action (Cancel carries Esc, Move carries Ctrl/⌘
  Enter). It lists `list_boards` minus the current board and
  minus the boards the signed-in agent is not a member of (one paged
  `list_boards { member: true }` read when the daemon announces
  `MEMBER_BOARDS_FEATURE` (`moveBoard.ts`), else one
  `list_members` read per board, four at a time, paging until the agent is
  found or the list ends; a board whose membership cannot be read stays and
  the daemon decides). Choosing one reads it: `get_board_view` with
  `per_status: 1` (its statuses and labels), every member (`list_members`,
  at most the member limit), every project (`allProjects`: `list_items`
  pages until the cursor ends), and the task's key there
  (`get_item` of `<slug>/<key>`). The status picker defaults to the
  category mapping (`moveBoard.ts`: the first task status by position in the
  task's category; a linked Duplicate-role task (`duplicate_of` set) stays
  a duplicate, so the dialog shows no status picker for it and never sends
  `status`, which the daemon refuses for it; an orphaned local
  Duplicate-role task maps by category and shows the status picker; in
  hosted mode a Duplicate-role task without a visible `duplicate_of` uses
  `duplicate_unknown` so default submit sends no `status` and picking a
  status overrides it if unlinked; none is the "no status in this category"
  refusal before a status is picked) and the project picker to "No project". The preview lists the
  board (the number is assigned on submit), the status, labels kept and
  dropped (by name, case-insensitively, onto labels that apply to tasks;
  of the mapped labels in one target label group only the first by folded
  name, then id, is kept, as the daemon keeps it, and the others are
  dropped),
  project and parent cleared, people auto-joined (owner, subscribers, the
  waited-on agent; inactive ones are named but not joined) or the
  member-limit refusal, a key clash, child tasks, and the item's files
  against the per-board quota (`limits.attachment_board_quota_bytes`; the
  target's current usage is not on the wire, so only "its own files pass
  the quota" refuses here). A refusal disables Move. Move is the
  confirmation: `move_item_board` under one idempotency key per choice, with
  `if_version` from the card; a daemon refusal shows in the dialog
  (`conflictText` words `no_status_in_category`, `has_children`,
  `key_exists` and `quota_exceeded`) with the choice kept.
- **Following the task.** The panel follows its card: when the card it holds
  differs from the route in board or number (`movedRoute` in `route.ts`:
  the move's answer, the departure row of a move made elsewhere, or
  `get_item` resolving an old number's alias, on another board or on the
  task's own board after it moved away and back), the view
  replaces the route with the task's current one (`navGuard.ts`'s
  `relocate`, so Back never returns to an address that only redirects):
  unsaved drafts ask first, and when the move goes ahead App replaces the
  entry's address with `replaceState` (its `{ i }` kept, no entry added, no
  event) and routes. Never `location.replace`: it leaves the entry with no
  state, which App took for a new entry, so a refused follow was undone to
  the wrong entry, again and again under a comment draft (PR #93 gate):
  `#/b/<slug>/i/<n>`
  in a board view, `#/unified/b/<slug>/i/<n>` in the unified view when it
  lists that board (else the board view).
- **Dependency rows.** A dependency or dependent that moves to another
  board re-reads the open item (`item_board_changed` is a dependency event
  in `item.ts`), so its row (and "Blocks") names the new board and number;
  the row is then cross-board and kept fresh by the 30 s re-reads. A
  dependent on another board moving onto this one re-reads at once too
  (its arrival row is on this stream).
- **Store rules** (`board.ts`, committed case "a task moving to another
  board" in `board.test.ts`). `item_board_changed` has a departure row on
  the source board (`departure: true`) and an arrival row on the target;
  each carries the card after the move. The departure takes the card off the
  view and its column's total (the column it left, from the status change's
  `from`, else where it was held), and remembers the departure's version:
  no card at that version or older (a page or answer read before the move)
  brings it back, and a card naming another board (an answer read through
  an alias) is never merged. Unlike a tombstone this ends when the task
  moves back: its arrival is newer. The arrival adds the card like a new
  task (bottom of its column) and adds one to its column's total whether or
  not a page fetched after the move already holds the card: totals move
  only with events, so a total read before the row never counts it, and
  one read after it is skipped by the seq rule. Both rows obey the usual
  seq rule (a replayed row changes nothing).
- **History**: one entry, "moved from intake#3 to web#42" (`changes`'s
  `board`, else the event's `from` and `to`), then the status, labels,
  project and parent rows, and the message. Both refs are links (a `ref`
  part: the slug as recorded, linked by the board's id, so the old ref
  opens the task through the alias and redirects, even after a rename).
  The cleared project and parent rows name the source board: their
  snapshots carry it (each move row's snapshots name their own board when
  it is not the row's), and in a move stored before then a
  board-less cleared one takes the move's `from` board. More generally,
  every history item part names its board (`describeEvent`): a snapshot's
  own, else the board its event was written on, so an entry from before a
  move (a dependency added on intake as `#2`) still names and links
  `intake#2` once the panel shows the task on web, never `web#2`. A departure row never shows in
  an item's activity (`isDeparture` in `history.ts`: the item store never
  adds one live, and the panel's feed drops one), as the daemon's item
  history and item-scoped activity skip it; the source board's activity
  panel shows it, being that board's row. A board's activity names each
  item with the board its card is on (`ItemInfo.board`, and the move's
  `to.slug`): a task moved away links to its new board by id and reads
  `web#42` (`itemLink` in `activity.ts`), never this board's slug with
  the new number. The activity panel's **Edits**
  filter admits `item_board_changed` live, as the daemon's `edits` group
  selects it.
- **Inbox**: the `board` topic reads "Moved".

## Board filters and sort

The board view's toolbar has a **Stale** select (Off, 1h, 4h, 1d) and a
**Sort** select (Rank, Activity), shown only when the manifest has
`item.owner_activity` (`stale-filter`, `sort-mode`).

- **Stale**: keeps owned cards whose later `owner_active_at` or
  `owner_assigned_at` is strictly older than now minus the threshold. The
  card needs at least one clock. Client-side over the
  loaded cards, like the other filters (`isStale` in `filters.ts`), reading the
  shared minute clock (`views/clock.ts`), so cards turn stale as time passes.
  Not in the URL. "Clear filters" resets it; the sort is not a filter and stays.
- **Activity sort**: orders each column's loaded cards by the same liveness
  clock, oldest first, with unowned or clockless cards last and ties in rank order
  (`sortByActivity`). The store keeps
  rank order, so a column that has not paged in fully is ordered among what it
  has. A card whose owner turns active or stale moves at once.
- **Drag under the activity sort**: reordering within a column is off. A drop
  on the same column does nothing and shows a toast to sort by rank. A drop on
  another column is sent with `position: "top"`, so no rank is computed from
  the sorted order; the drop-message prompt, when on, still comes first.

## Subscription levels

Phase 07 (gap I3): a
subscriber hears `all` activity, `status` changes (the default: moves,
claims, releases, ownership, dependencies cleared; not comments) or
nothing (`none`, "Muted", still subscribed). Shown only when the
manifest has `item.subscription_levels`; the card is unchanged.

- **Panel**: subscriber names sit beside presence dots. Members use the Add
  subscriber menu to add an active agent at the default level. The bell
  beside Subscribe sets the initial level. The bell on a subscribed row
  changes its level. The viewer's row has Unsubscribe and other rows have
  Remove. Row actions appear on hover or focus, and stay visible on touch.
  Read-only viewers see names and levels. Writes follow the panel's rules.
- **Store** (`store/item.ts`): levels come from `get_item`'s `subscribers`
  and are versioned with the card: a read replaces them when newer, an
  `item_updated` patches them from its `subscription_level` changes when
  newer, and a write's answer shows the written level only when newer than
  the held levels, without advancing them (earlier events still apply). A
  level not known yet shows as "…".
- **History** (`history.ts`): `subscribed @x at status changes` (`muted`
  for `none`), `changed the level of @x from status changes to all
  activity`, `unsubscribed @x`. A subscriber add or removal now has an
  `item_updated` carrying the level next to its `subscribers_changed`; the
  item feed and the board activity panel show it once, from the former
  (`withoutSubscriberPairs`: a `subscribers_changed` whose write's
  `item_updated`, same item and card version, carries a level change is
  left out). The Subscribers activity filter admits level changes live.

## Waiting on someone

Phase 09 (gap I8): an item
can wait on an agent with a question (`set_waiting`, `clear_waiting`; a
comment by that agent clears it). Everything below needs the manifest's
`item.waiting`, except the card chip, which shows whenever a card carries a
wait. The question is agent-written item content, at most 2 KiB: a text
node on the card, in "Waiting on you" and in the panel's section; markdown
in the activity feeds' wait entries, built only by the sanitising renderer
(`Markdown`, DOM nodes, never HTML).

- **"Waiting on you"** (`views/Waiting.tsx`, `store/waiting.ts`; header of
  the board picker and every board view; one feed per session like the
  inbox): `find_items { waiting_on: <signed-in agent id>, limit: 50 }`
  across boards, newest question first; the count reads "N", or "N+" past
  the page (`waiting-toggle`, `data-count`). The panel (`waiting-panel`)
  lists `board#n Title`, who asked and how long ago, and the question
  (`waiting-entry`, `data-ref`), each linking to the item's panel on its
  board. It reads again (one read at a time; anything meanwhile is one
  read after it) on a `waiting_on` notice from the private inbox stream
  (`InboxUi.onEvent`) or an `overflow` digest (one may be folded in at the
  unread limit), after every successful inbox snapshot (a snapshot's
  notices are never replayed as events, and the first may land after the
  feed's own first read; `connectInbox`), when its panel opens, and on an
  open board's events that
  change a wait on the agent or touch a listed item (cleared, re-asked,
  renamed, deleted).
  With `wait.multi`, select the viewer's `waits` entry before sorting or
  reconciling rows. Use its asker, age, preview and question count, not
  the oldest wait's. With choices, answer in the list. With only a count,
  the row says “2 questions: open the task” (or project) and links to the
  item panel. Only the panel loads choices. Keep an old draft read-only.
  A wait on the agent that changes on a board it does not have open
  reaches the view only through that notice (one is sent when someone else
  clears or re-asks it; an answer by the agent's own comment happens in an
  open board, whose event refreshes the view).
- **Card**: one `waiting-chip` for the viewer's question or the oldest,
  with `+N` for other recipients, also in the accessible name. Local
  filters and board move previews include every recipient.
- **Panel** ("Waiting on" section, `waiting-section`, `data-waiting`, both
  kinds): show each open question by ID, who asked whom and when.
  The recipient sees Clear and the asker sees Withdraw. Other viewers need
  confirmed membership and a named wait with `wait.guard` to see Clear….
  They must confirm before the web sends `force: true`. If membership is
  lost or the wait changes or ends, the dialog closes with the reason.
  Each `clear_waiting` uses the shown wait's ID when
  supported and the item version at the press. A replacement invalidates
  that target. "Ask…" opens an agent picker and a question field
  (`set_waiting`). The picker leaves out the signed-in human. With `wait.multi`,
  Ask adds a recipient. Confirm rewriting your question for the same
  recipient. Only Redirect sends `replace`, for your sole question.
  Check the ID and start time for both: a restored question keeps its ID.
  Guard both with `if_version`. Show the former recipient and the `replaced_wait` preview; keep its ID in `data-wait`.
  Show the count while loading choices. Offer Try again only when the latest
  read for that activation ends without choices. Keep the panel and drafts.
  Older daemons keep the single-question flow. A question
  past 2 KiB (UTF-8) is refused before sending; the daemon's
  `invalid_request`/`not_found` show inline (`waiting-error`), other
  failures as the panel's notice; the panel's write rules apply. Answering
  is a comment: the waited-on agent's comment clears the wait in the same
  transaction, and its `item_updated` updates the card. When a structured
  wait ends, the recipient's open panel keeps a dismissible status. It keeps
  the old questions read-only only if they have an unsent answer draft.
- **Quick reply** (`waiting-reply`, `WaitingSection.tsx`): directly below
  the highlight when the wait is on the signed-in agent, a markdown box
  (`waiting-reply-text`) whose Reply (`waiting-reply-post`) or Ctrl/Cmd+Enter
  posts a text-only comment through the lazy `store/quickReply.ts`. Use
  the normal comment box to reply with files. Quick reply requires the
  daemon's `comment.if_version` feature and sends the exact version of
  the item read that verified the draft's wait, plus that question's ID
  in `clear_wait` with `wait.multi`. If the panel already
  holds a newer version, it reads the item again first. A changed question
  or confirmed version conflict keeps the draft and settles its key;
  the panel applies the full item read and returns focus to the editor.
  The editor stays mounted and read-only during the write and clears on
  success. It is also read-only while a reload is pending. If the answer
  is lost, sending the same draft while its wait still passes preflight
  resends the first attempt's exact params (its text and version) with
  the same key, never a version ahead of the read that verified it. Once the wait closes, the panel does not resend;
  the draft stays read-only and removable. A replacement wait gets an
  empty editor with its own undo history.
- **History** (`history.ts`): a wait asked or asked again is the row
  `waiting on @x` with the question as `Described.question`; the item
  feed shows it like a comment (`wait-entry`: the asker as `@name` like a
  comment's author, the row and the time on one header line, then the question as markdown,
  `wait-question`), the board activity panel as a text excerpt like a
  comment's (`activity-question`: its rendered text, `markdownText`). `no longer waiting on @x (answered by
  comment)` / `(cleared)` stay one line; a `waiting_on` change with
  neither side readable is skipped as malformed.
- **Inbox**: the `waiting_on` topic reads "Waiting".

## Settings, drop messages, instructions editor

- **Drag and drop**: the board and Unified views request the drag module
  when they mount. Card clicks, Enter and item links work while it loads.
  A grab before it loads does not move the card. The status catalogue
  loads drag and drop with the catalogue.
- **Settings** (header menu): "Ask for a message when I move a card to
  another column", **off by default**, stored per viewer in `localStorage`
  (`board.settings`); unavailable storage falls back to off and keeps a
  change for the open view only.
- **Drop message**: with the setting on, a drop into another column opens
  a dialog (optional markdown, at most 4 KiB) before the move. The dialog
  (`DropMessage.tsx`) loads lazily in its own chunk when a drop
  is pending.
  `move_item { message }` keeps it in the status-change event (history,
  notifications). Cancel leaves the card. Reorders within a column never ask (under the
  activity sort they are off, see "Board filters and sort").
- **Instructions editor**: on the board settings page (its Instructions
  section). The header's instructions panel keeps the read view, and its
  Edit (`instructions-edit`) is a link to that section, shown as before: to
  board admins, hidden from a known non-admin or non-member, shown while the
  role is unknown. A save refused with `forbidden/admin_required` marks the
  viewer a non-admin and closes the editor. Where the daemon announces
  `board.instructions_edit`, Save is one write, `update_board { instructions,
  if_instructions_version: <the editor's base> }`: a change since the base
  (another save, an agent's `--append-instructions`) is refused with
  `conflict/instructions_version_mismatch`, and the page then reads
  `get_board`, shows the newer text (`instructions-conflict`), keeps the
  draft and takes the newer version as its base, so saving again replaces
  it. An older daemon has no precondition: Save reads `get_board` first and
  treats a version past the base the same way; that check and the write are
  two requests, so a change landing between them is not caught there. A
  live version bump while editing shows a notice. The guarded save is a
  precondition (critical): `item.test.ts` covers it with a stubbed RPC.

## Board settings

The board's settings page, laid out like Linear's team settings (the
owner's guidance: an agent-first, Linear-like system): a section nav on the
left and one section at a time, each with its own address.

- **Routes.** `#/b/<slug>/settings` (General) and
  `#/b/<slug>/settings/<section>` (`general`, `instructions`, `members`,
  `statuses`, `labels`; an unknown one shows General). They share the task
  view's route key, so the page renders inside the task view (its toolbar
  and columns hidden) with the same controller, stream and store, and
  opening or leaving it never reloads the board. The header's gear
  (`board-settings-open`, on both views) opens it; "Back to the board"
  (`settings-back`) returns to the task view. A rename keeps the address on
  the same section under the new slug (`replaceState`, as the board view
  follows renames), and App keeps the view's route key for the new slug
  (`onSlug`), so the next section change, Back or gear never remounts the
  view; the alias is dropped once another view is routed to. With the
  daemon's `board.slug_aliases`, an address naming a former slug
  (`#/b/<old>`, `<old>/settings`, `<old>/i/12`) loads the board and is
  rewritten to the current slug the same way; so is a unified item link
  (`#/unified/b/<old>/i/12`): a slug no loaded board has is resolved with
  `get_board` (which follows aliases) to a board by id, a current slug
  always winning, and the panel opens as for the current slug. A slug not
  found (or not readable) opens nothing; any other failure frees it for the
  next open of the link, and a retryable one retries on its own up to three
  times (after 1, 2 and 4 s) while the link stays open. `c` does not open the create
  form there.
- **Icon and color.** General offers the picker to confirmed admins when
  the daemon announces `board.appearance` and `board.appearance_guard`.
  The board icon in the header opens the picker in place from General, or
  links to General from another view. The picker and its CSS load when it
  opens. General shows the board mark beside the picker. A valid pick
  previews the draft there and in the header. The mark in General has a
  "Not saved" label during the draft. "Discard icon and color edits" restores
  the saved appearance.
  Escape and outside presses close the picker and keep the draft.
  General's Save and leave check handle saving and discarding. Save checks
  the daemon's manifest before sending the changed fields with `if_appearance` through
  `update_board`. If an older daemon takes over between the check and write,
  it ignores the guard and the last authorized write wins, as on main. A failed
  save keeps the draft. A conflict offers Use current and Save mine. Save mine
  uses the current appearance as its next precondition. The hosted access-end
  reload clears the draft. A same-store reload keeps the picker input and
  pauses writes while the board and role are being confirmed. The picker
  follows Linear's grouped choices and
  keeps the existing General Save action.
- **Unsaved changes.** Each section registers what it holds unsaved
  (`trackDirty`, which puts it in the tab's draft registry under the
  section's name; see "Unsaved drafts"): General's drafts (name, description, move policy, icon and color, a typed
  new slug), the open instructions editor with a draft changed from the
  text it opened with (an agent's append meanwhile shows the "newer
  instructions" notice but leaves an untouched editor clean), and an open
  status or label editor or a typed new name. While any is dirty (and
  access is not lost: an unknown role still counts), leaving asks first with App's question
  ("Discard unsaved changes?", naming the sections, `unsaved-sections`):
  in-app links (section nav, Back, the gear, any `#` link, its
  address compared as `location.hash` spells it, percent-encoded) are
  stopped before they navigate, and any other hash change (typed, the
  browser's Back or Forward) goes through App's guard (`navGuard.ts`).
  `hashchange` fires after the browser has moved, so App undoes the move
  while it asks, leaving the history as it was: each
  entry records its position in `history.state` (`{ i }`, given in
  `popstate` when the tab arrives on it, kept with anything else there;
  every `replaceState` keeps it), so Back or
  Forward is undone with `history.go` by its distance (and "Discard
  changes" redoes it), and a new entry (a typed address, `location.hash =`)
  is left by going back one: the address the viewer asked for stays ahead,
  as Forward, and no copy of the page's address is left behind. App skips
  the arrival its own undo causes. "Discard changes" goes on; "Keep
  editing" (or Escape) stays with the drafts. When the drafts turn clean
  while the confirmation is open (a save in flight lands, or access is lost
  and its drafts are dropped), the leave the viewer asked for goes ahead
  as if Discard had been chosen. An access link pasted into the tab
  (`#token=…`) is no exception: its token leaves the address at once, but
  App adopts it (a new session, which remounts every view) only on
  "Discard changes" (then the switch question when another agent is at
  stake, as below); "Keep editing" keeps the current session and drops the
  pasted token unstored. A refused link is undone like any refused new
  entry (its own entry, without a token, stays ahead), and a later adoption
  shows where it pointed in that entry's place (see "History is one
  lifecycle with the token"). Closing or reloading the tab gets the browser's
  `beforeunload` warning (App's, for any registered draft). Nothing dirty, nothing asked: a pasted link is
  adopted at once, as anywhere else.
- **Lazy chunk.** `BoardSettings.tsx` (the page, General with the danger
  zone, Instructions, Members), `SettingsCatalog.tsx` (Statuses, Labels),
  `settingsKit.tsx` (the confirmation dialog, the colour field, the swatch)
  and `store/statuses.ts`; figures under "Bundle budget".
- **Who sees what.** Only a known admin edits (where the daemon has no
  `board.roles`, a known member). Anyone else (a known non-admin, a
  non-member) sees every section read-only, its controls hidden or
  disabled, with "Only board admins can change settings."
  (`settings-readonly`). An unknown role is read-only too: "Checking your
  role…" (`settings-role-checking`) while the membership read is in flight,
  and, when it failed (an error, or the viewer not found within the read's
  page budget), an error with Retry (`settings-role-error`,
  `settings-role-retry`; the board view shows `membership-error` and
  `membership-retry` the same way, since the join prompt cannot show
  meanwhile). A reset snapshot of the same store (a stream reset,
  `snapshot_required`, a 410) keeps the role already known while it is read
  again, so an admin's open editors and drafts survive it; the re-read's
  answer wins, a failed re-read shows the error with Retry, and a snapshot
  from another store forgets the role (`board.test.ts`, critical). An
  unknown role only stops saving (`editable` false: Save disabled or hidden,
  writes refused with "Your role on this board isn't confirmed yet…"); it is
  not a loss of access (`lost`), so open editors, confirmations and drafts
  stay, still count as unsaved, and can be saved after Retry. The page
  carries `data-editable` and `data-access` (`edit`,
  `read-only`, `checking`, `failed`). A `forbidden/admin_required` refusal
  (a write sent before a demotion reached the page) marks the viewer a
  non-admin, and a role change for the viewer (an event or the page's own
  answer) applies live: access is then lost (`data-access="read-only"`), so
  a demotion or refusal closes every open editor and confirmation, drops
  the drafts, and the page sends no write. A non-member
  also gets the board's join prompt.
- **What the daemon enforces.** With `board.roles`, `update_board` needs an
  admin for the slug, name, description, instructions and move policy (the
  slug, name and description; an older daemon lets any
  member change those three), and so do statuses, roles, adding and
  removing members and `delete_board`. Label writes need only membership on
  the daemon: keeping them to admins is the page's rule alone.
- **Writes.** `update_board`, `create_status`, `update_status`,
  `reorder_statuses`, `delete_status`, `create_label`, `update_label`,
  `delete_label`, `set_member_role` and `delete_board`, each with an
  idempotency key per action and parameters (a retry of the same change
  replays the first answer; another change gets a new key). An answer from
  another store id is not applied and reloads the board. Refusals show the
  daemon's message inline in their section or dialog (the last admin, the
  Duplicate status, the 32-status cap, a taken slug); a 401 signs out.
- **General.** Name, description and the move policy ("Card moves": any
  member, or only a card's owner and admins), saved together; an untouched
  field follows the board live, and an edit typed while a save is in flight
  is kept (only the drafts that were sent are cleared). The slug: "Rename…" opens a confirmation
  that says what the rename does and enables Rename only once the new slug
  is typed (compared trimmed and lowercased, as the daemon stores it). With
  `board.slug_aliases` (`slug-rename-alias`): old addresses, `board`
  commands and `old#12` references keep working, the old slug stays
  reserved for this board (another board gets `conflict/slug_reserved`),
  and agents should switch to the new slug; on an older daemon it spells
  out what stops resolving. The danger zone at the
  end: "Delete board…" asks for the slug typed, sends `delete_board` and
  goes to the board picker, unless the viewer moved to another board while
  it was in flight.
- **Former slugs** (manifest `board.alias_release`;
  `store/aliases.ts`, lazy with the page). Under General, the slugs a rename
  left behind (`get_board`'s `aliases`, sorted as given), with a line saying
  old links and references keep working through them (`former-slug`,
  `data-slug`; `former-slugs-empty` when none). When the board's read
  fails, the section stays shown with the page's load-error notice and
  Retry (`former-slugs-load-error`), which reads the board again. An admin releases one with
  Release… (`former-slug-release`) behind the page's own confirmation
  (`Confirm` in `settingsKit.tsx`, as the rename and delete: "Release web?
  Links using it stop working, and any board can take the slug."; the kit's
  `ConfirmDialog` would make the page load another stylesheet that the
  first load would have to name); anyone else sees the list read-only. The list
  follows reads and the stream by seq, as the board store reconciles a
  page with events: a release is a `board_updated` with `fields:
  ["aliases"]` and its slug in `released_alias` (changes empty); every read
  newer than the last read applies (the first one always, even after an
  event), and a release newer than a read's cursor stays applied on top of
  it, whichever arrives first. Releases are guarded per slug (a replay of
  the same slug changes nothing), so the page's own release answer never
  hides another admin's older release of another slug. A slug rename re-reads the board (it adds one).
  A new timeline (another store id, or the board store's timeline changing
  on a restore) forgets every seq and takes the next read (committed in
  `board.test.ts`, "AliasList"). A refusal shows inline (`former-slugs-error`; a slug
  released meanwhile reads "That former slug isn't this board's any more"
  and the list is read again); a rename past the cap shows "This board
  already keeps 32 former slugs; release one first." in its confirmation.
  The board activity panel reads a release as "released the former slug
  web".
- **Instructions.** The read view, its version, and the editor moved from
  the header's panel (`settings-instructions-edit`; the editor's own test
  ids are unchanged). See "Settings, drop messages, instructions editor".
- **Members.** `list_members` rows with presence (as the Members panel) and,
  for admins, a role picker per member (`member-role-select`, `data-role` on
  the row) sending `set_member_role`; a refusal (the last admin) shows the
  daemon's message and puts the picker back. With the manifest's
  `board.members_admin` (hidden on an older daemon), admins also add and
  remove members: "Add member" (`member-add-form`: an agent picker of active
  non-members from `list_agents`, `member-add-agent`, read once when the
  section opens; a role, `member-add-role`, member by default; `member-add`)
  sends `add_member` (never for an existing member: the agent is checked
  against every `list_members` page first, since the list shows 50, and a
  member is added without a role, which the daemon never takes as a
  demotion), and each row's Remove (`member-remove`) asks first (a
  confirmation saying their claims, owned items and item subscriptions stay
  until handed off, and that the last admin cannot be removed) and sends
  `remove_member`; the daemon's refusal shows in the dialog. On the
  viewer's own row both ask first, in their own words: picking "member"
  opens "Make yourself a member?" (`confirm-demote-self`: you will lose
  admin rights on this board; Cancel puts the picker back), and Remove opens
  "Leave this board?" (`confirm-leave`). Removing oneself is leaving: the
  page turns read-only. A demotion closes an open removal or self-demotion,
  as it closes every editor.
- **Statuses.** A tab per kind (`status-tab`, `data-kind`). Rows
  (`status-row`, `data-name`, `data-category`, `data-role`) in board order;
  create (name, category, optional colour; appended), edit (name, colour,
  category, with a warning when the category changes that `task next`,
  dependencies and done counts follow it), reorder by dragging a row or from
  the keyboard (focus a row, Shift+Space, arrows, Space or Enter; Escape cancels)
  through the board's `dnd/` module over one list of fixed 44 px rows, and
  delete with a required "Move its items to" (any other status of the kind
  but the Duplicate one). As in General, a create clears its form, and an
  edit closes, only when nothing was typed while it was in flight; a kept
  editor continues from the saved status (labels likewise). The Duplicate status (`role: "duplicate"`) shows
  "protected": no Delete, the category picker disabled, and the reason
  said. When a status category changes from done to open, the tasks in this
  status become open again and keep their old assignment and owner activity times.
  `reorder_statuses` sends every status of the kind, the Duplicate one
  included.
- **Labels.** Rows by name with each group's labels after it (`label-row`,
  `data-group`, `data-applies`); create and edit name, colour, group (a
  label outside any group: groups are one level deep) and applies-to; delete
  warns that the label is removed from every item that carries it.
- **Confirmations** (`confirm`, `confirm-input`, `confirm-ok`,
  `confirm-cancel`) are modal dialogs: focus moves to the first field (else
  Cancel), Tab wraps inside, Escape cancels (not while the write is in
  flight), and focus returns to what opened it. While the write is in flight
  the buttons are `aria-disabled`, not `disabled`, so focus stays inside.
- **Colours** are set through the CSSOM as a custom property (`--swatch`),
  and only when CSS hex; the colour field sends `#rrggbb` (a 3- or 4-digit
  colour is expanded, an alpha dropped, only when changed). All
  agent-written text (names, descriptions) is rendered as text.
- **Store rules** (critical, `board.test.ts`): statuses carry no version, so
  `StatusSets` keeps, per status, the seq it is known as of, plus the
  newest full set's seq and the ids deleted. A full set (`get_board`, an
  `update_board` or reorder answer, `statuses_reordered`) replaces only rows
  no newer than it and drops the rows it leaves out; a row (an event or a
  create/update answer) applies when newer than the held row, or, when not
  held, when not older than the newest full set; a deleted id never comes
  back. Positions stay dense (0..n-1), the daemon's invariant: only a full
  set at least as new as the newest one held places rows (its own rows
  deleted since are dropped and the rest renumbered in its order; an older
  set brings content only), a deletion closes its gap (the daemon says so
  only with `status_deleted`), and a row's update never moves it
  (`update_status` cannot), and a status not held yet in a read set goes
  after every placed one (the daemon appends creates; a mid-list one comes
  with a `statuses_reordered`). A create's answer ahead of the stream (its
  seq past the newest event applied) shows its status at once but
  provisionally, after every placed one, until its own `status_created`
  (or a full set) places it in the stream's order, so another client's
  earlier create lands before it. So deletions in any order, before or after an
  older read, leave the daemon's order and an appended status lands last,
  in the project set too, which no board reload corrects (the page sits in
  the task view). The sets are read on mount and after every board reload (events in
  a gap were missed); another store id starts over. The page taps the
  stream before its first read answers, so until a store id is known the
  first cursor seen sets it: an event that lands first is kept, and the
  older read applies around it by seq. A reorder shows its
  order at once (an overlay over the held set, statuses it did not name
  after it) until its own answer or refusal ends it, so a competing
  `statuses_reordered` during the request does not flicker it; the answer
  then applies by seq, so the newer of the two orders wins. `MembersList`
  keeps the seq each member's role is known as of (a page's cursor, a
  `member_role_changed` event, a `set_member_role` answer): an older source
  changes nothing, and a page read before a role change does not undo it,
  the first page included (the first cursor seen sets the store, as for
  the status sets). Membership is kept the same way: a join or an add
  (`member_joined`, an `add_member` answer) and a leave or a removal
  (`member_left`, a `remove_member` answer) patch the rows by seq, so a
  page read before one neither restores a removed member nor drops an added
  one, and a page's members count as present as of its seq, so an older
  removal answer does not drop them. Retry after a failed read
  (`MembersList.retry`) reads the first page again when that failed (a
  refresh forgets the page token), else the next page. A join or leave also re-reads the list (events carry no delegate
  details), and the rows stay shown until the re-read's first page lands.
- **Timelines.** A backup restore keeps the store id and can rewind seqs,
  so the board store counts timelines (`BoardStore.timeline`): a snapshot
  from another store, or one taken after a stream reset or
  `snapshot_required` (`BoardController.reset`), starts a new one; a reload
  within one (a status event of the view's kind) does not. On a reload in
  a new timeline the page forgets every seq it holds (`StatusSets.reset`,
  and `MembersList.refresh` resets: rows, tombstones, roles, the store id)
  before reading again; a reload within one keeps them, so a delayed answer
  from before it (an add after a removal) still changes nothing, and an answer to a request sent in the old timeline
  (a write's, a `get_board`) is not applied. A reload within a timeline only
  re-reads, so the page's own status changes (which reload the task view)
  never blank the list or drop the focus. The board store's membership and
  role seqs start over in a new timeline too, and the Members panel resets
  its list on every reload.

## Store rules

The store implements ARCHITECTURE §5 "Application rules" and §8.2
"Reconciliation" exactly: versioned cards, totals adjusted by event `seq`
(never by pages), tombstones, the counter map, per-column request
generations, and a full reset on `snapshot_required` or a new `board_id`.
These rules are a critical contract (`AGENTS.md` "Test policy"): a change
to any of them extends a unit test in `src/store/*.test.ts`. Other UI
changes are proved with scratch tests (`*.scratch.test.ts`,
`*.scratch.spec.ts`, ignored by git) and need no committed test.

**Optimistic priority** (the cards' quick picker, `setPriority`): the card
shows the chosen level at once, without a version change. While the write
is in flight, every newer card the store takes (event, page, fetch) keeps
showing it, and the newest priority the server is known to hold is kept
aside; a later pick of the same card takes over from an earlier one. The
answer or a refusal ends the pick: the card shows that kept priority again
(a refusal rolls back to it, never to a stale one), and the answer then
merges by the strictly-newer version rule like any card, so whichever of the
answer and a competing `item_updated` is newer wins, in either order. A
snapshot drops the pick (the snapshot and the write's own event decide);
`item_deleted` drops it too. `store/board.test.ts` ("priority quick
picker") covers it.

A board view shows one item kind (`get_board_view { kind }`); the store skips
the other kind's item, counter and status events (their seq still counts),
except that in the task view project events keep the project filter's list
current (by version, with tombstones). The counter map covers
`comment_count`, `child_count`, `task_count`, `open_task_count` and
`attachment_count` (from the card that `attachment_added`/`_removed`
carry; they do not bump the version).
The label catalog comes with the snapshot and follows `label_*` events by
version; a deleted label's items arrive as their own `item_updated` events.
The settings page's label writes apply their answers by version too
(`applyLabel`), and a label it deleted is kept as a tombstone (`dropLabel`,
like `label_deleted`), so a late event from before the delete does not
bring it back; every snapshot forgets the tombstones (it says which labels
exist; a restore can bring one back in the same store).
`board_updated` events carry no instructions text: when `fields` names the
instructions, the controller re-pulls `get_board`.

Membership of the signed-in agent is read after each snapshot
(`list_members`, stopping at the page that would list it) and follows
`member_joined`/`member_left` for that agent; each source carries a seq and
the newest wins. A known non-member can read a local board and open its
Instructions panel from the join notice. "Join board" (`join_board`)
becomes the primary action, and creation and drag are unavailable until
joining. A `conflict/not_a_member` answer to a move restores the card and
shows the same notice. Hosted access requires an administrator grant.

The viewer's role is read the same way: `list_members` carries `role`, and a
`member_role_changed` for that agent updates it (the newest seq wins). `admin`
stays unknown (`null`) until read, and on a daemon without `board.roles`. The
board's `move_policy` comes with the snapshot and follows `board_updated` events
whose `fields` name it.


The label, project, PR, category and stale filters narrow the loaded cards
of each column (the column keeps paging while too few match); totals stay
the board's, shown as `matching/total`. The activity sort orders them (see
"Board filters and sort"). The category filter reads the card's
`status_category` (falling back to its status's category). A category-only
`item_updated` (`fields: ["status_category"]`, sent when a status is
reclassified) carries no version bump, so the board and panel stores accept
it at an equal version and change only the category.

**Item fields** (`views/ItemFields.tsx`, `itemFields.ts`; shown when the
manifest has `item.fields`; a lazy chunk loaded when the item has a field or
on "Add field"): the panel lists the item's fields as plain text
and adds, edits and removes them with `update_item { set_fields |
unset_fields }` and the card's `if_version`, retrying once after a version
conflict only while the field still holds the value the edit started from
(otherwise "changed meanwhile", and nothing is overwritten). The client
checks the core rules first (key pattern, 1–512 characters on one line, at
most 32 fields) and shows server errors inline, keeping the draft.

**Owner liveness** (manifest feature `item.owner_activity`): `owner_activity`
moves a card's `owner_active_at` without a version bump, so the board store
keeps, per held card, the seq that value is known as of. An event applies only
when its seq is newer and its `owner` is still the card's owner. A card
replacing the held one by a newer version keeps the held `owner_active_at`
when it is from a newer seq about the same owner and assignment time. An
incoming card can update activity without a version bump under those same
conditions. Reopening a task by a move refreshes the assignment time. The
badge still reads `owner_active_at`.
An event for a card not held yet is kept (the newest per item) and applied
when the card arrives, if it is newer than that card's source and about its
owner. `item_deleted` drops it; past the map limit the store sets the overflow
flag, and the board reloads, as for counters. Owner activity is never a
history or activity-feed entry. The detail store (`item.ts`) applies the same
rules to its one card; a write's answer has no seq, so when it is newer by
version, the later of the two `owner_active_at` values wins for the same owner
and assignment time.

## Board roles and the move policy

Phase 10 (gap I9; ARCHITECTURE
§3 "Membership"). The daemon enforces admin-only operations and the move
policy; the UI only hides or hints.

- **Known non-admins** do not see the instructions Edit button or the
  description-revision purge. A refused write (`forbidden/admin_required`, or
  `conflict/owner_only` on a move) marks the viewer a non-admin.
- **Admin chip**: a known admin sees an `admin` role chip in the header
  (`role-chip`, `data-testid="viewer-role"`). The board view carries
  `data-admin` (`true`, `false` or `unknown`) and `data-move-policy`.
- **Owner-only moves**: under `move_policy: owner`, a known non-admin's cards
  that are someone else's or unowned get `data-locked`: a dashed border and a
  title such as "Only @x or a board admin can move this card". It is a hint;
  the daemon decides.
- **Refused moves** (pointer or keyboard) roll the card back. An `owner_only`
  refusal toasts the owner: "Only @x or a board admin can move ..." (for an
  unowned card, "Only a board admin can move unowned cards on this board.").

## Mentions in the panel

Shown when the manifest has `mentions`. `views/MentionField.tsx` wraps a
field its caller renders (a textarea or a one-line input) with the `@`
autocomplete: the description editor (lazy,
`DescriptionEditor.tsx`; Edit) and the new inline title editor (lazy,
`TitleEditor.tsx`; Rename;
Enter or Save; Escape or Cancel; `if_version` conflicts handled like other
panel edits). Typing `@` lists board members first, then other agents and
humans, filtered by prefix; arrow keys move, Enter or Tab picks, Escape
closes only the list, and the field gets `@name `. The presence badge
is phase 14's `PresenceDot` from the session's presence cache, passed as `MentionDirectory.presence`.
After a save, `unresolved_mentions` (with `unresolved_omitted` as "N more"),
`not_subscribed` and `mention_notices` dropped as `rate_limited` show inline
without blocking it (`mentionNotes.ts`, loaded only then). The item store holds the title and description mentions with
the exact text they were read for and re-reads on a newer version, a
rename containing `@`, or a recorded mention change. History rows read
"mentioned @a @b in the description" (agent chips, as in the subscriber rows) and "removed the mention of @c from
the title" (also on `comment_added`), and the activity panel has a
Mentions filter. The inbox shows `mentioned` notices with their ref; a
`mentioned` notice about a comment links "Open the comment on slug#n" and
opens the item's panel (other comment notices keep "Open slug#n"). The
create form's description has the autocomplete too.

**The rich comment input** (Linear-style mention chips,
agent-aware) is where comments are written: the comment box and the
"Waiting on you" quick reply. `views/RichInput.tsx` is a lazy chunk
(`richInputLazy.ts`, `lazyPanel`), so neither the first load nor the item
panel's chunk carries it; the model and its rules are `richText.ts`.

- A plain-text contenteditable (`plaintext-only` where supported; an
  older browser that refuses the value gets `true`) with
  `role="combobox"`, `aria-autocomplete`, `aria-controls`,
  `aria-expanded`, `aria-activedescendant` and the box's label (no
  `aria-multiline`, which ARIA does not allow on a combobox); Enter is a
  newline, Ctrl/Cmd+Enter posts (both boxes). The comment box posts with
  one idempotency key per draft (`DraftKey`), so a retry after a lost
  answer replays rather than duplicating. While the panel is frozen for a
  reload, Ctrl/Cmd+Enter does nothing, as the disabled Post button.
- Input methods: a key with `isComposing` or keyCode 229 is the input
  method's, and an Enter within 500 ms of `compositionend` (Safari's
  commit Enter for a CJK conversion) is swallowed, so a confirmed
  conversion never adds a newline, picks or posts (checked in headless
  WebKit).
- Typing `@` and a prefix opens the typeahead (board members first, then
  other agents and people, each with kind and presence; agents disabled
  or expired by their live presence are neither offered nor chipped);
  arrows move (the selected option scrolls into view),
  Enter or Tab picks, Escape closes only the list. It does not open after
  `\@`, in inline code (closed, or a backtick still open before the `@`)
  or a fence, in a URL (with a scheme, `www.`, or a bare `host.tld/...`,
  as the daemon finds them), a link destination or an email address
  (`x+@host.tld`, `**@host.tld`): where the daemon would not read a
  mention either. A picked dotted handle right after email punctuation
  is stored with a space before it (`** @bob.dev`), so it stays a
  mention. Every edit (pick, paste, cut, Enter, a chip deletion) goes
  through the same demotion, and a read-only box (posting, posted)
  closes its list and takes no pick. A caret move (Left, Right, Home,
  End) or any selection change (`selectionchange`, Ctrl/Cmd+A) re-reads
  the query even with the list open, and Enter or Tab re-reads it before
  picking, so a pick replaces the `@prefix` at the caret or the key does
  its normal job; Shift+Tab never picks. URLs are found in one forward
  pass per text (`urlRanges`), so a long text without spaces stays fast. Fences close only in
  their own container: a quoted fence does not close an unquoted one.
- A pick becomes a chip (`mention-chip`, `contenteditable=false`,
  `role="img"`, `aria-label="@handle"`, the handle in a `bdi`): a presence
  dot, `@handle`, and a "waiting" flag when the item waits on that member.
  Its title and `aria-description` give the status: for an agent, kind,
  presence, harness ("via claude") and "delegate of @x"; for a person,
  presence and board role; for either, "this item waits on them". It
  follows presence live (`MentionDirectory.presenceOf`). There is no
  delivery state: delivery channels are local-administrator only (a
  separate follow-up may add a summary).
- Backspace right after a chip (Delete right before it) removes it whole;
  pasted text is plain, and its `@names` that are mentions of active
  agents become chips. A chip that a paste or an edit leaves where the
  daemon would not read a mention (after a backslash, in code, in a URL,
  a link destination or title, or an autolink, or an email address as
  the daemon reads one, or past the daemon's per-text limits of 20
  distinct names and 64 occurrences, counting typed names too)
  turns back into `@handle` text (`demoteChips`), so the box never shows
  a mention that notifies no one.
- Copy and cut give the stored text (a chip as `@handle`), never the
  chip's rendering; the "waiting" flag is generated content
  (`data-waited`), so a selection or a drag never carries it either.
- Escape with the list closed stays in the box (the panel's Escape skips
  contenteditable fields, as it skips textareas), so a draft is never
  lost to it.
- The value is the stored text: each chip serializes to `@handle`, with a
  space added where neighbouring text would extend the name or hide the
  `@` (`a@b`, `@bob.x`), so a chip is always a real mention that notifies
  and renders as before in the feed, history and the CLI. A value set
  from outside (cleared after posting) rebuilds the editor from the text.

## Item pickers

`views/ItemPicker.tsx` (its own lazy chunk: Dependencies and Sub-tasks import it, and Relations loads it only for its forms) is the one item picker:
P1b's `Combobox` with an async source, `find_items { title, kind: task,
prefer_board: <this board>, limit: 20 }` (manifest feature
`item.title_search`; `views/itemSearch.ts` follows the continuation token,
up to five requests, since a request reads a bounded number of rows and a
page can be empty while later ones match, and names other boards by slug,
read before the rows are built): this board's matches first, then other boards', each
row `board#n title` with its `StatusGlyph` (icon slot) and its status
(count slot: this board's status name, else the category). Up and Down
move, Enter picks, Esc closes; #78's guards keep a fast typist from
picking a stale row, and an empty or failed search shows its state with
Retry. A typed reference (`12`, `#12`, `board#12`; `looksLikeRef`: a board
needs its `#`, so `release2` is title text) offers the kit's create row
("Add #12") instead of a search, and the form's own Add button still sends
the text as typed. Used by the dependency picker, "Relate" and "Mark as
duplicate of…"; built for later pickers to reuse: the same Combobox core,
the icon, count and shortcut slots, `kind`, `exclude` and the create row.
`e2e/tests/item-detail.spec.ts` ("the dependency picker finds a task by
part of its title") is #27's smoke.

## Omni-search

A maintainer asked for "an omni-search area on boards to easily search/filter
tasks with a fuzzy matched search input" (#33's P2e). It
follows Linear's in-view filter and `⌘K`:
- **Search field:** `SearchField` (P1b's kit, `src/ui/SearchField.tsx`), first
  among the board's and the unified view's filters ("Search tasks", "Search
  projects" on the project view). `/` focuses it; Esc clears it, then leaves
  it; Clear filters clears it too.
- **Filter in place:** the columns narrow live to the cards that match, in
  rank order. A card matches when every word of the query matches its title
  (fully) or its ref (`web#12`, `#12`), key, label names, owner or PR
  references (weighted lower); an exact ref or key wins. A filter that hides
  cards makes a column load its next pages as it would on scroll, so a
  match not loaded yet arrives.
- **Fuzzy matcher:** `src/search/fuzzy.ts`, standalone and pure (the
  type-to-filter and the palette reuse it), and lazy: the views load
  `src/search/filter.ts` (with `cards.ts` and the matcher) on the first
  non-empty query, and the query hides nothing until it arrives; only the
  field, the shortcuts and the `?q=` helpers are in the first load. Tiers: exact, prefix, word
  prefix, substring, subsequence (3+ letters, not spread out), one typo (4+
  letters; two from 8), each word scored and averaged; it returns the
  matched spans for highlighting. `src/search/cards.ts` applies it to a card.
- **The address:** in local mode, the query is `?q=` on the view's hash (`#/b/web?q=login`,
  `#/unified?q=login`, kept when an item opens or closes), one free-text
  criterion that the filter text can carry later (the free-text
  chip). `route.ts` strips it before matching a route. Hosted mode keeps
  the query in page memory.
- **Quick open:** `⌘K` / `Ctrl+K` (from anywhere in the view, a field too)
  opens the palette (`src/search/Palette.tsx`, a lazy chunk): a modal
  combobox over providers (`src/search/providers.ts`). The board view's are
  its loaded cards (fuzzy, best first), then the daemon's title search
  (`find_items { title, kind, prefer_board }`, manifest feature
  `item.title_search`) for items not loaded yet, this board's first; the
  unified view's search every shown board. Rows show the title with its
  matched letters marked and `web#12 · Status`; Enter or a click opens the
  item (another board's item opens on its board, or in the unified view).
  A daemon without the feature leaves the loaded cards only; a failing
  request leaves them too.
- **Linear:** Linear's in-view filter and its `⌘K` are the model. A
  departure: `/` focuses the view's search field rather than opening a
  separate search page, and quick open finds items only until a later command-palette change adds
  commands.
- **Tests:** `board.spec.ts` ("omni-search: …": `/`, filter in place with
  `?q=`, Esc, the in-place filter paging to an unloaded match, quick open
  with a typo and highlight, Enter opening the item, and the daemon's
  result for an unloaded task).

## Priority

The priority picker. No server change: `update_item` takes `priority`.

- **Panel**: the Priority select (see "Item detail panel").
- **Cards** (the board view and the unified view, which share `Card.tsx`):
  P1b's `PriorityIcon` at the card's top right (bars for low, medium and
  high, a mark for urgent, dashes for none, shown only while the card is
  hovered or has focus). The urgent card keeps its red left border. The
  icon is a button (`priority-button`, `data-priority`, out of the tab order
  so Tab still goes card to card) titled "Priority: High (P)"; the card's
  accessible name says the priority unless it is none or unknown.
- **Quick picker**: the priority menu of the property pickers (below): a
  click on the icon, or `p` on the focused or hovered card (through the
  shortcut registry, so never while typing; not during a keyboard drag,
  which owns the keys), opens P1b's `Menu` (`priority-menu`) at the icon:
  Linear's levels as radio rows (`priority-<level>`) with their icons and
  digits, focus on the current level. The primitive places it (below, or
  above near the window's bottom), moves with the arrows, Home and End,
  picks with Enter or a click, and closes on Esc, Tab or an outside press,
  giving focus back to the card from the keyboard or a pick; its keys never
  reach the board. `0`–`4` pick at once, on a card and in the panel's
  menu (Linear's numbers: 0 none, 1 urgent, 2 high, 3 medium, 4 low). A pick sends `update_item { priority }`
  with a fresh idempotency key through `setPriority` in `store/boardWrites.ts`,
  using the card's own board controller. The pick applies optimistically
  (see "Store rules"). A refusal rolls back and shows a toast
  ("Join this board to set the priority of demo#4." for a non-member; a 403
  gets the app's own toast). In the unified view the column reorders at once
  (its order is priority first); when that (or a rollback) moves the card
  out of its column's rendered window, the column scrolls to it and the card
  gets the focus back (a card that left the column gives it to the card now
  at its old place).
- **Linear**: followed: the icons, the level order, the `P` key and the
  digits, the optimistic pick. Departure: the panel keeps its Priority
  select (`P` in the panel opens the menu at it; when the panel did not
  have focus, Esc gives it to the Status button, never to the select,
  whose type-ahead would turn the next key into a write).

## Property pickers

One family of menus on P1b's `Menu`, the same on a
card and in the item panel, for status, priority, owner, labels, project
and parent. No server change: `move_item`, `update_item` (`priority`,
`add_labels`, `remove_labels`, `create_missing`, `project`, `parent`) and
`set_owner`, each with a fresh idempotency key and `if_version`.

- **Code**: the entry side is `views/properties.tsx` (the shortcuts, the
  target lookup and the chunk loader, about the size of the old priority
  loader). The lazy chunk `properties/lazy.ts` holds the menus
  (`properties/PropertyMenu.tsx`), a view's open-menu controller
  (`properties/picker.tsx`: the `0`–`4` keys, focus kept on a moved card),
  the card's write target (`properties/target.ts`), the item write queue
  (`properties/queue.ts`) and its stylesheet (`styles/properties.css`). `properties/model.ts` is pure: the label tree,
  the toggle and the `Group/Name` parser.
- **Members**: lazy `properties/MemberPicker.tsx` supplies the searchable
  rows for Owner, Lead, Add subscriber, Ask, Redirect, the create form's
  Owner and Subscribers fields, and Add member in board settings. The caller
  owns the candidate list and the write. Add member only offers candidates
  outside the loaded roster and checks membership again on submit.
  Pickers with board membership information mark agents outside the board
  with “Not a member”.
- **Menus** (`<kind>-menu`), each with the current value(s) checked and
  type-to-filter:
  - **Status** (`status-option`): the item kind's statuses with their
    category glyphs. A card's pick is the board's optimistic move to the
    column's top; the panel's is `move_item` to the top. Both send
    `if_version`: a move another session made meanwhile is refused, never
    overwritten, and the refusal says "it changed meanwhile" (the item is
    read again).
  - **Priority**: above.
  - **Owner** (`owner-me` "Assign to me", `owner-none`, `owner-option`): the
    board's active agents. Card menus share a directory read and can
    refresh it on reopening. The panel uses its current directory. From a card, `set_owner` with `if_owner` (the
    owner as shown): another agent's item is never taken over from a card;
    the refusal says "Someone else owns demo#4 now. Open the task to take it
    over." The panel's Owner row and `A` open the same menu.
    Its take-over confirmation stays open through a refresh. A change of
    owner or access closes the question and gives the reason.
  - **Labels** (`label-option`, `label-group`): multi-select (the menu stays
    open). A label group is a nested submenu of radio rows: picking another
    label of the group swaps it in (the daemon's exclusive groups). A
    label's color shows as a dot (a checked hex color only). Typing a name
    the board lacks offers "Create label “x”" (`update_item` with
    `create_missing`), and `Group/Name` offers "Create “Group/Name”
    (group/label)": the group is found or created, then the label in it
    (`create_label`), then applied; a name another session took meanwhile is
    read back from `list_labels` and used. A name the board already has in
    another group (or a grouped label named as the group) is refused, never
    reused: names are unique on a board. The same choice runs the catalog
    writes and applies the label. A group shows its
    labels that apply to the item even when the group label itself applies
    to the other kind.
  - **Project and parent** (`project-option`, `parent-option`,
    `project-none`, `parent-none`): #27's title search (`find_items`
    through `searchItems`), this board first; "No project" / "No parent"
    detaches.
- **Writes**: card pickers use the existing per-item queue
  (`properties/queue.ts`). Task and project panels use one in-flight
  property write. Their rows disable during a write or refresh and while
  card choices are pending for the item. An open picker keeps its filter
  and shows “Saving…” while its choices wait. A refresh updates the
  current choice and item version before it enables picks again.
  A pick uses the displayed item version at the time of selection. A
  refusal shows by the property. The panel applies successful answers
  before their events arrive.
- **Input**: menu searches and inline creation share a query check.
  Search requests use the normalized text. Creation accepts complete
  valid input. Names, titles and the typed filter are shown through
  `redactText`, including when used in attributes.
- **Panel**: the menus edit status, priority, owner, labels, project,
  parent and estimate. Due and target dates use the date picker.
  Subscriber actions use the same write state and version precondition.
- **Shortcuts** (the registry, scope `card`): `S` status, `P` priority, `A`
  owner, `I` assign to me (at once), `L` labels, `Shift P` project. They act
  on the focused card; else on the open item when focus is in its panel;
  else on the card under the pointer (whatever has focus meanwhile); else
  on the open item. Never while typing, in a dialog or in an open menu (the
  registry's guard), and not on a card being dragged. `Shift P` on a
  project does nothing (a project has no project).
- **Linear**: followed: the keys, the menus' shape, groups as submenus,
  inline creation, "Assign to me". Departures: a card never takes an item
  over from its owner (the panel asks first); Parent is a More actions item.

## Unified view

A maintainer asked for "a unified board that pulls all of my boards into a
single view, purely for my viewing benefit". The maintainers' design
decisions:
- **Entry and route:** "Unified" at the top of the board switcher (the board
  picker), at `#/unified`. Tasks only (projects stay per board), from every
  board the viewer can read, which is every board `list_boards` returns.
- **Columns by status category:** six fixed columns (Backlog, Queued,
  Active, Review, Blocked, Done, in category order). A card stays in its own
  board's status and shows that status's name when it differs from its
  column's title. The board view has no collapsed Done column, so neither
  has this view.
- **Order:** priority (urgent first), then the board (by slug, bytewise, as
  `list_boards` returns them, then id), then the card's status position and
  rank, then id. Rank is per board, so there is no reordering within a
  unified column. The order is exact: with the manifest feature
  `board.unified_column` each column pages the daemon's
  `get_unified_column` (50 cards a page, more as the column scrolls), so an
  urgent task deep in one board's column shows first however little is
  loaded. An older daemon falls back to ordering what each board's own pages
  loaded (50 per status first), and only then does the header say so
  ("Ordered among 50 loaded of 120").
- **Moves:** a drag (mouse or keyboard) to another category moves the card
  to its own board's first status in that category, by position (never the
  Duplicate status), at the bottom, through the normal `move_item`. The
  board's move policy, preconditions and waits apply as on the board. A
  board without a status in that category refuses the drop ("Board beta has
  no Review status."), and while dragging, that column is shown as not
  droppable for the card (`no-drop`). A drop within the card's own column
  is refused with a note.
- **Board filter:** a multi-select in the filter bar, only on this view,
  remembered per viewer in `localStorage` (`board.unified.boards`, every
  access in try/catch). It is a menu button (`board-filter-toggle`,
  `aria-haspopup="menu"`) over a `role="menu"` of `menuitemcheckbox` rows
  (`data-board`, `aria-checked`): one line each, the slug truncated with
  the board's name and slug as the tooltip, and "All boards" after a
  separator while some are chosen. Enter, Space or Down opens on the first
  row (Up on the last); Up, Down, Home and End move one roving focus (the
  pointer moves it too); Space or Enter toggles and keeps it open; Escape
  closes and refocuses the toggle; Tab or a click outside closes. The label (by name, since labels are per board), PR
  and stale filters work as on a board.
- **Cards** show a board chip (the slug; the board's name on hover) in place
  of the ref's slug. Opening a card shows its normal item panel over this
  view, at `#/unified/b/<slug>/i/<n>`; closing it returns to `#/unified`.
- **Data:** each board keeps its own `BoardController` and store, loaded
  with `get_board_view`. Columns page `get_unified_column { category, boards?,
  limit: 50, after? }` (up to 200 named boards). Local mode waits for every
  board and names only explicit subsets. Hosted mode pages as boards load,
  names ready IDs for explicit selections and resets on first snapshots too.
  A page's cards go to their boards' stores like fetched items
  (`applyForeignCards`: strictly newer versions, or an equal version
  carrying a fresh rank for a card whose rank a `column_reranked` made
  stale; a card past a loaded column's range is held, not placed), and the
  column shows every held card
  of its category up to the last card a shown board took (`through` in
  `store/unified.ts`; all of them after the last page), so live events keep
  it exact between pages: a card raised above `through` shows at once, one
  lowered past it waits for its page. A page answered for an older
  generation is dropped. Every column's pages reload on a board's reload
  (its store was replaced), on another Board filter and on a renamed board;
  a `column_reranked` reloads its category's. Without the feature, near a
  unified column's end each board status in that category with more pages
  loads its next page, and `store/unified.ts` merges what is loaded. One event stream carries every board (`/api/v1/events?board=…&board=…`;
  one per board would exhaust the browser's connections), opened from the
  first loaded board's cursor. Each board's first load (and any later
  reload) restarts the stream, so live updates start with the first board
  loaded and a slow board holds up no other ("Loading 1 of 3 boards…"
  meanwhile). A restart resumes from the stream's own position, or from a
  board's snapshot cursor when that board loaded or reloaded since the
  stream opened and is older, so the gap is replayed once and nothing older;
  each controller drops what it already has. A stream reset (the cursor is
  gone) drops the position and resets every board; the stream reopens with
  the boards whose new snapshots have landed, never from a cursor the reset
  invalidated. The item route resolves a board's current slug before any
  board's original one, and a board that still exists before a deleted one.
  A board's reload reloads only the item panels open on that board.
  **Load and retry** (`store/unifiedLoad.ts`): the view
  keeps at most 2 `get_unified_column` requests in flight, because the
  daemon gives `query_items` pages 2 read connections. A waiting request
  starts in this order: first pages, then later pages. In each group, the
  columns on the screen go first, then the workflow order. A retryable
  `unavailable` sends the same request again by itself, after a jittered
  wait (50 % to 150 % of the base wait). `query_busy` (the page never ran)
  and a lost connection retry 3 times (about 250 ms, 1 s and 2.5 s).
  `query_budget` (the page used all of its time) retries 1 time (about
  1 s). This one retry is agreed with the orchestrator: `query_budget` tells
  a client to narrow the filter, but the unified view has no filter to
  narrow, and one retry covers a page that was slow only because the daemon
  was loaded. A second `query_budget` shows the manual Retry. Meanwhile the column shows "Loading…". A retry keeps the request's
  generation, so a reset drops it. The view drops its waiting requests and
  its retry timers when it closes. A column whose next page still fails (in
  the fallback, after the board view's retries) shows "Could not load more
  tasks. Retry", as on a board. The manual Retry starts the automatic
  retries again.
  The policy (`autoRetryDelay`) lives in `api/client.ts`. `ApiClient.rpc`
  applies it by itself to the reads in `RETRY_BUSY_METHODS` (`get_agent`,
  `list_agents`, `list_members`), but only to `query_busy`
  and `query_budget`: one busy answer never empties the Members panel, the
  mention list or the mention chips, and never flashes an error. An abort
  ends the wait with no second request.
  A board deleted meanwhile leaves the view and the Board filter, with a
  notice naming it.
- **The board view's settings apply:** with "ask for a message on drop" on,
  a cross-category drop asks for the optional `move_item` message first.
- **Linear:** like a Linear view across teams, each board (team) keeps its
  own workflow, the columns are the shared state categories (as Linear's
  state types are), and the Board filter is the view's team filter; the
  wording ("Unified", "Board", "No matches") and the keys (Escape, the
  keyboard drag) match the board view. Like Linear's cross-team views, the
  server orders the column, so the order is exact while paging stays lazy.
  A deliberate departure: no manual ordering within a unified column, since
  rank is per board, so the order is fixed (priority, then board, then
  rank).
- **Board and List layouts:** a Board / List toggle in the toolbar and the
  `v` shortcut switch between the six category columns and the lazy
  `GroupedList` (`ListView.tsx`, shared with per-board list view without
  faking a single `BoardCtx`). List requires server-ordered paging
  (`board.unified_column`): when that feature is absent, the toggle and `v`
  shortcut are not offered and Unified stays in Board layout. The layout and
  collapsed category groups are saved separately in `localStorage`
  (`board.view.unified`). Route, filters, server paging (`Load more` / `Retry`
  per category group) and the item opener stay outside the layout switch; an
  open peek stays open across layout switches. On close, focus stays on another
  control in the view if it is still on the page. Otherwise Unified reveals or restores
  focus to the matching row or to the active layout control. List rows
  show the board chip, owning-board labels and owning status note when it
  differs from the category title (kept visible and truncated below 768 px),
  filter their links through `egressText`, and disable drag.
- **Tests:** `store/unified.test.ts` (category mapping, the cross-board merge
  and order, an event on one board updating only its card, the drop targets,
  and the server order: held cards up to `through`, merged by version, live
  changes across it), `list-view.spec.ts` (per-board list and unified
  board/list switch with filter preservation, open peek and focus return),
  `security.spec.ts` (unified list row links redact a token-shaped search
  query), and `board.spec.ts` ("unified: …": two boards, the
  Board filter, a drag that moves a card to its board's status, a refused
  drop, the panel; and the daemon's order with an urgent card past a
  board's first page). The daemon side is the store conformance case
  `unified_column_contract`.

## Creating items

"New task" in the task view's toolbar and "New project" in the projects
view, a column header's "+" (which presets that status; the Duplicate
column has none) and `c` (when focus
is not in a field or a dialog) open `CreateItemForm.tsx`, a lazy modal
dialog. It asks for a title, a markdown description (with the `@`
autocomplete), the status (the preset, else the board's first queued
status, else its first; never the Duplicate status), a project (tasks), labels
(one per group), and an optional owner and subscribers, and sends
`create_item` with `position: "top"` through `createItem` in `store/boardWrites.ts`.
Its fields are the kit's (docs/design/forms.md): `TextField` and `TextArea`
(the `MentionField` wraps the kit field and finds its textarea), `Select`
for Status (with its glyph) and Project, `SelectMany` for Labels (led by
their dot), and the shared searchable `MemberPicker` for Owner and
Subscribers. The form starts loading the member picker when it opens.
The optional fields say so in their labels. Cancel shows `Esc`
and Create shows `Ctrl/⌘ Enter` (the `shortcut` prop). Its own rules are in
`styles/create-form.css`, loaded through `views/sidePanelStyles.ts`.
One idempotency key covers a draft: a double submit or a retry after a lost
answer replays the first item, and a draft edited after a failure gets a new
key. The answer's card is merged by version and the `item_created` event
counts it, in either order, so the card shows once and the column total
moves once (`store/board.test.ts`); the item panel then opens on it. A
refusal for want of membership shows the join prompt and, in the form, a
note with its own Join board button (the draft is kept); a 401 signs the session out; other errors show in the form. Focus
stays in the dialog (Tab wraps), Escape closes an open or loading picker
before the dialog, and Ctrl/⌘ Enter submits even from a picker's search field.
A create in flight keeps the form open until its answer. Closing the form
returns focus to its trigger. `board.spec.ts` ("create: …") covers a
task from the board view, a column's "+", `c`, and a project from the
projects view.

## Inbox rules

One inbox per session (`createInbox` in `views/Inbox.tsx`), shared by the
board picker and every board view, so navigation keeps its stream; a daemon
whose manifest lacks the `inbox` feature gets no inbox button.

- **Start**: `list_inbox { unread_only: true }`, then the private stream
  (`GET /api/v1/inbox/events`) from that list's cursor, and `inbox_counts`
  for the badge.
- **Paging**: unread pages first, then every message newest first, so the
  panel shows unread first, then the newest read ones.
- **Links** (`refLink`): a message about an item reads the item by its
  stable id and links it on the board it is on now, with that board's slug
  and number; a task moved since the message (phase 17) opens at its new
  place, never the message's board with the new number. A deleted item
  falls back to the message's board.
- **Events** apply once, in private `seq` order (a replayed seq is ignored).
  A message only moves forward, unread → read → removed: a late page never
  un-reads or restores one, and removing an unknown id is harmless.
- **The count** starts from `inbox_counts` and follows the events
  (`message_received` +1, `messages_read` −1 per id, counted once whether
  the event or this tab's own `read_messages`/`mark_read` answer reports it
  first). After a burst of events it is confirmed with `inbox_counts`;
  that answer, and `X-Board-Unread` on any RPC response, are dropped when an
  event was applied after their request was sent.
- **Reset**: an inbox stream reset invokes the access-end path in hosted
  mode. In local mode the inbox re-lists and
  restarts from the new list's cursor. Replaying events after a reconnect
  does not itself reload the page. A hosted overflow digest reads the inbox
  again. The tab checks its board list before it uses the new cursor.
  In hosted mode, an inbox stream reset or a manual reload discards a comment
  or reply draft that is not posted.
- **Board access**: the server refuses board reads and writes after a hosted
  grant ends. For daemons that list `board_access_ended`, the tab opens
  scoped views when the first inbox read succeeds, fails, or reaches five
  seconds. The inbox shows an error and Retry on failure or timeout. It
  retries the hosted read automatically, with a delay from one to 30 seconds.
  The Waiting on me feed starts with the hosted session.
  Before it uses a cursor, the tab checks the boards from its views,
  selectors and result lists. This includes the first cursor if it displayed
  boards, including on a daemon without `board_access_ended`.
  If the list omits a board, the tab checks it by ID. A confirmed missing
  board starts the access-end path. The tab retries a failed check. After
  five seconds without a valid check, the connection screen replaces scoped
  views. Retries and overflow digests share that deadline. The tab gives
  each re-list or board check up to 60 seconds before it aborts the read.
  A new overflow waits for the running check, then runs one follow-up check.
  After three checks in a row receive an overflow, the tab pauses the checks and offers **Try again**.
  `ApiClient.rpc` records boards from display replies in hosted mode.
  Every hosted access-end path clears the
  page and shows the notice. For an automatic reload, the tab records its
  reload time and a pending notice in session storage. The next session
  check consumes the flag and displays the notice.
  A repeat inside one minute clears the page without another automatic
  reload. A tab whose daemon lists the event waits a random delay of up to
  three seconds before an automatic reload. The navigation list reads
  again on focus, certain view changes, board changes and stream recovery.
  The hosted unified view also checks every 15 seconds.
- Opening a message calls `read_messages`; its body (and, for
  `board_joined`/`instructions_changed`, the referenced instructions) is
  shown as plain text. Its `ref` links to the item's detail panel on its
  board (`slug#n` resolved with `get_board`/`get_item`), or to the board
  view when the item is gone or there is none. Senders show as `@name` (`get_agent`, once
  per sender) or `system`.

## Presence

Phase 14 (maintainer request). The daemon derives presence; the UI caches it per session and never stores it. Wire and frame rules are in ARCHITECTURE §4 and §5.

- **Gate.** Nothing shows without the manifest's `presence` feature (`hasPresence`). With it, `createPresence` makes one cache per session, disposed with its owner, and the session's stream opens with `?presence=1`.
- **Cache** (`store/presence.ts`, `PresenceCache`). Each entry keeps the `presence_rev` it is known as. Within one incarnation a higher counter wins, and an equal counter from a snapshot also wins, since it describes the same state. A different incarnation is not comparable: seeing one re-snapshots every known id. Frames are held while a snapshot is in flight and applied once it settles; past 2,000 held frames they are dropped and another snapshot follows.
- **Snapshots.** Ids with no entry go to `get_presence` in batches of at most 200 distinct ids, coalesced into one flush, with one request per id in flight. Ids the daemon omits (unknown agents) are not asked again until a resync. `invalid_request` and `not_found` are not retried; other failures retry with backoff from 1 s to 30 s.
- **Resync** after a stream reset, after every accepted connection (the first included) and after a lagged stream. Ids the views asked about are re-read; ids learned only from frames are dropped and learned again. Entries for unasked ids are capped at 20,000.
- **Embedded presence** (a card's owner, a member row, a `list_agents` row, an inbox sender) only seeds an id the cache does not know. It never overwrites an entry, and any rev'd value replaces a seed.
- **Where dots appear.** `PresenceDot` (`views/Presence.tsx`) sits before a card's owner, the item panel's owner, subscribers and comment authors, inbox senders and each Members row. Picker options carry the text as their `title` (`presenceTitle`). The shape is the state: filled for active, ring for inactive, struck for disabled, dashed for expired. The dot's `title` and `aria-label` read `@name: active`, `@name: last seen 3h ago` or `@name: never seen`, with `· delegate of @x` appended when the read carries a parent (phase 11).
- **Members panel** (`views/Members.tsx`). The board header's `members-toggle` opens it, one per board; it shares its place with the inbox, instructions and activity panels. Rows come from `list_members` with the role chip and presence text. The daemon sends them active first, then by name, and `byPresence` keeps that order as frames change it (`presenceOrder`, shared with the settings page). Board events are applied to the list as they arrive (`MembersList.applyEvent`): joins, leaves and role changes patch the rows by seq, and a join or leave also re-reads the list, keeping the rows shown meanwhile (see "Board settings").
- **Text, not color.** The state is always text (`presenceText`, `title`, `aria-label`). Names are agent-written and rendered as text, never as markup.
- **Push reach**. `DeliveryMark` (`views/DeliveryMark.tsx`, words in `deliveryText.ts`, styles in `styles/delivery.css`) shows the read's optional `delivery` summary: a quiet bell in `--fg-quaternary` for `ok` and `retrying`, the warning triangle in `--fg-warning` for `degraded`, and nothing for `no_channel`, `inactive`, an unknown state or no summary (absent means unknown, never unreachable). Its `title` and `aria-label` say the state and the last delivery on the minute clock (`Push reachable · last delivered 5m ago`, `Push failing · last delivery failed 2h ago`) and nothing else. It appears in each Members row (`member.delivery`, before the status, in the row's free space, so the name and the status never move), in each row of the board settings member list (`member.delivery`, after the spacer and before the role control, because there the status follows the name, so the name, the status and the role control never move), in a fixed slot at the end of each `@` option (both lists, from the `list_agents` row), and after the handle in each rich-input chip (built by `deliveryMarkElement`, hidden from assistive technology; the words join the chip's title and `aria-description`). No request is made for the marks. It is its own lazy chunk (`DeliveryMark-*.js`, about 0.8 KB, and its CSS, about 0.2 KB): the Members panel, `BoardSettings` and `MentionMenu` (lazy chunks themselves) import it statically, and `RichInput` imports it with a dynamic `import()` the first time a `@` query starts or the box holds a chip, so a task open never loads it. Until it arrives, a chip has no mark and no push words, and the `@` options keep an empty `delivery-slot` (its width is in `styles/mentions.css`, loaded before the mark), so nothing moves when it lands; a failed load leaves the box working without marks and is tried again on the next `@` or chip change. The first load pays only the chunk's file names in the preload map (about 40 B).
