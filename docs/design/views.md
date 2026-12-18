# Views

Back to [DESIGN.md](../../DESIGN.md). Spacing and surfaces:
[layout](layout.md). Actions: [buttons](buttons.md). Behavior and data
rules for each view: docs/agents/web.md.

## The model, after Linear

| Linear | fleet-board | Route |
| --- | --- | --- |
| Sidebar | Left nav | every view but the task page |
| Workspace's team list | Board picker | `#/` |
| Team | Board (`slug`) | `#/b/<slug>` |
| Team's issues, board layout | Task view | `#/b/<slug>` |
| Team's issues, list layout | Switch layouts per board. List groups items by status and does not support drag. | `#/b/<slug>` |
| Team's projects | Project view | `#/b/<slug>/projects` |
| Issue, opened over the list | Item panel | `…/i/<number>` |
| A view across teams | Unified view | `#/unified` |
| Inbox / Triage: a list and the selected issue | Waiting on you view | `#/waiting`, `#/waiting/b/<board id>/i/<number>` (a link by `<slug>` is accepted) |
| Team settings | Board settings, instructions, members | |

Follow Linear's model where it fits: boards are teams with their own
workflow (statuses), views narrow without leaving the board, filters are
chips in place, and an item opens over its view rather than replacing it.
fleet-board departs where agents need it: a board has **instructions**
(read by agents when they join), items can **wait on** an agent, and
presence shows who is live.

## The top bar

Every view opens with one top bar, in this order:

1. Where you are: `fleet-board / <board name>` with the slug quiet beside
   it, or the view's name (the board picker, Unified). This is the view's
   `h1`, kept compact as in Linear: `--text-s` at 450.
2. A spacer.
3. The board's own panels (Instructions with its version, Activity,
   Members) and its tools (Find PR).
4. What concerns the viewer across boards: "Waiting on you", then the
   inbox.
5. Who the tab is signed in as, or the "Not signed in" / "Reconnecting…"
   chip. The signed-in chip opens My Activity only if the daemon lists
   `activity.filters` in its manifest.

My Activity shows the signed-in viewer's own actions across readable
boards. It opens in the same side panel as board Activity. Board chips
identify where actions occurred. Item links use the item's current
location. Boards, Projects and action types narrow the feed. Older reads
the next page. Window focus refreshes the feed. Escape closes the innermost
control first. Closing the drawer returns focus to the signed-in chip.

The top bar never recreates navigation the left nav already gives, and
never adds a speculative utility. A view's own actions (New task, filters,
sort) go in its toolbar, not the top bar.

## Board picker

A list of boards the viewer can read, with "Unified" first. One row per
board: its name, its slug in mono, nothing else that does not help choose.
An empty picker says why (no boards yet) and what to run
([feedback](feedback.md#empty-states)).

## Left nav

The left nav (`views/LeftNav.tsx`), labeled "Boards and views":
"Unified", then each board the viewer can read, with the current entry
marked (`aria-current`). The brand's "Board list" link opens the picker,
which shows descriptions. An empty sidebar links to the board list; a
failed board read offers Retry. On wide screens the toggle, `[` and
`⌘B` / `Ctrl+B` dock or hide it and save the choice per browser. Hidden
navigation has no tab stops. Hover the toggle or the left edge below the
top bar, or focus the toggle with the keyboard, to peek without moving the
view. Tab moves into the peek. Esc closes it and returns focus to the
toggle; a click on the toggle docks it. Touch does not peek. Below 768 px
the toggle and shortcuts open or close a drawer without saving the choice.
The nav shows on the board, unified and picker views and the item peek, not on
the full task page, which keeps the whole width. It loads as its own chunk
once a view shows with no item open, so a task opened by its address does
not load it.

## Board view

- **Toolbar**, under the top bar: the Tasks / Projects switch (a segmented
  control, Linear's view switch), then the filters and sort in place
  ([search](search.md)), then the view's primary action, "New task" or
  "New project".
- **Columns** are the board's statuses in order. A column header shows the
  `StatusGlyph` (P1b), the status name, the count in quiet ink and `+`
  (create here). The Duplicate column is hidden while it is empty.
- **Cards** carry, in this order: the ref in mono, the title, then one meta
  row of what helps scanning (priority, labels, owner with presence, counts,
  pull requests, waiting on). A card previews the panel; it never copies
  it. Facts the board does not have are left out, not shown as "None".
- A join prompt replaces the toolbar's write actions for a non-member,
  never the board itself: reading stays possible.

## Unified view

Tasks from every board the viewer can read, grouped by status category in
either the Board or List layout (switched from the toolbar or with `v`, saved
separately from per-board layouts; List requires server-ordered paging and is
offered only when `board.unified_column` is present). Each card or row shows
its board chip in place of the ref's slug, shows its own status name when it
differs from the category title (kept visible and truncated on narrow list
rows), and opens its normal item panel over this view without changing the
layout or filters. List layout has no drag; closing a peek reveals or restores
focus to the matching row or the layout control. Like a Linear view across
teams, each board keeps its own workflow; the departure is that the order
within a category is fixed (priority, then board, then rank), since rank is
per board. Wording and keys match the board view.

## Waiting on you view

The items whose question waits on the viewer, from every board, in one
list on the left (about 360 px, with its own scroll), and the selected item
in the main panel (the item panel's `pane` layout). The top bar's "Waiting
on you" opens it; its chevron opens the quick view (the dropdown) as
before.

- **Rows** show the title (one line, with an ellipsis), the ID in mono, who
  asked, the age of the wait and, for a structured wait, "N questions". The
  newest wait is first across all boards, up to the newest 500 waits
  ("Showing the first 500." past the cap). A new wait comes in at the top.
  The view hides sensitive text in the list and item panel.
- **The selection opens the item at once** (Linear's Inbox). Stream events,
  resets and list reads update the list only; a reset keeps the last rows,
  the selection and the focus until the reread replaces them. The open pane
  stays mounted so unsaved text, files and uploads are never dropped. When
  the viewer answers, replies to, comments on or clears the open item, the
  next visible row opens at the same scroll (else `#/waiting`) only when the
  item's history shows that this action ended that exact wait, the whole
  submission (its files too) has settled, and a list read that started after
  it no longer lists the item. When another client ends or replaces the wait
  or deletes the item, the open item stays in place with a note rather than
  advancing automatically. A move to another board rebinds the pane to the
  item there once nothing is unsaved; a restored store remounts it.
- **Ended waits stay in the list**, dimmed, until Refresh, a reset's
  reread or leaving the view. A server event for that exact wait marks it
  "Answered" when the viewer ends it or "Cleared" when another actor
  ends it. Row marks and pane advance share eight concurrent history reads.
  A new wait on the item shows it waiting again. J/K, Home/End,
  the count and the automatic advance skip marked rows.
- **The item's properties** fold under its title when the pane is 900 px
  wide or less, as the task page does on a window of that width.
- **Project tabs** change the content of the pane. The waiting address,
  selected row and list scroll stay in place.
- **Below 768 px** there is one column: the list, or the selected item.
  Back or Esc returns to the list, also while the address shows an item the
  pane cannot open (loading, failed, or not waiting on the viewer).
- **Departs from Linear:** the list holds waits on the viewer, not all
  notifications (the inbox stays separate), and the panel header has no
  Accept, Decline or Snooze: the wait's own form answers it.

## Item panel

The panel opens beside the columns and keeps them visible. Esc, Close or
Back closes it and puts focus back on the card. Order, top to bottom:

1. **Header**: the ref in mono, the title (`--text-xl`, 450, wraps in
   full), the panel's actions at the end ([buttons](buttons.md)), Close
   last.
2. **What needs a decision**: a wait on you with its quick reply, an owner
   conflict, a refused write. Never below the fold.
3. **Properties** as rows, label left and value right, each value its own
   picker: status, priority, labels, project or parent, owner (with
   presence and activity), subscribers. Linear keeps these in a side
   column; on a narrow panel they are rows.
4. **Description**, rendered markdown, with Edit.
5. **Sub-tasks** (tasks only; Linear's sub-issue block): a
   collapsible header with a progress ring and done/total, the child tasks
   ordered by status category and then by rank in their column (each
   property its own picker), "Hide done" (per viewer), and an inline "Add
   sub-task" that stays open for the next one. A new sub-task takes the
   parent's project and priority, never its labels; pasting several lines
   asks before it creates several. A card shows `done/total`.
6. **Related work**: dependencies, relations, pull requests, attachments,
   links. A section with nothing in it is one quiet line or is left out.
7. **Activity**: history and comments interleaved by time, the comment box
   last. With comment threads (`comment.threads`), each root
   comment is a card, as in Linear: its replies under it in creation
   order (more than three: the first, "N more replies", the last), the
   row actions at the end of each meta row (Resolve thread, Resolve with
   this reply, Reopen), and a quiet "Leave a reply" trigger that opens
   the rich input in place. A root with no replies and no resolution is
   the plain comment with Reply and Resolve thread in its meta row; it
   becomes a card when a reply arrives, it is resolved, or Reply opens
   its composer (the card is a lazy chunk; the comment stays in place
   while it loads). A resolved thread is one line (resolved, by
   whom, the root's first line) with its answer reply kept in view
   (`Answer` badge, success tone); the line expands to the whole thread.

Rarely used sections load lazily (docs/agents/web.md, "Bundle budget");
their place is reserved so nothing jumps when they arrive.

## Settings

Follow Linear's settings:

- A section is a text-only heading over **one bordered group**
  (`--line-*` hairline, `--radius-lg`) of rows.
- One setting per row: its label and one line of help on the left, the
  control on the right. An action is a row inside the group, not a loose
  button.
- A dependent setting sits under the row that enables it.
- A setting applies at once (a switch, a select) or saves with the group's
  one Save; never both in one group.

The viewer's settings today are the Settings menu in the top bar (stored
per viewer in `localStorage`). Board settings (statuses, labels, members,
instructions) follow Linear's team settings as they move into the UI;
admin-only rows are hidden from a known non-admin and refused by the
daemon regardless.

## Headings

Until P1b adds a heading part, use these steps and nothing else:

| Role | Type |
| --- | --- |
| A view's name in the top bar | `--text-s`, 450, `--fg-primary` |
| The item panel's title | `--text-xl`, 450, `--fg-primary` |
| A section with no box under it | `--text-m`, 450, `--fg-primary` |
| A panel section, a dialog body's title | `--text-s`, 450, `--fg-primary` |
| A small group label in a menu or list | `--text-xs`, 450, `--fg-secondary` |

The heading level follows the document outline (one `h1` per view); the
look follows the role. A dialog's title is the dialog's own title, never a
heading in its body. Headings inside rendered markdown start one level
below the panel's titles (docs/agents/web.md, "Markdown").
