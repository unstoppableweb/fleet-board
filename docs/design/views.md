# Views

Back to [DESIGN.md](../../DESIGN.md). Spacing and surfaces:
[layout](layout.md). Actions: [buttons](buttons.md). Behavior and data
rules for each view: docs/agents/web.md.

## The model, after Linear

| Linear | fleet-board | Route |
| --- | --- | --- |
| Sidebar | Left nav | every app view |
| Workspace's team list | Board picker | `#/` |
| Team | Board (`slug`) | `#/b/<slug>` |
| Team's issues, board layout | Task view | `#/b/<slug>` |
| Team's issues, list layout | Switch layouts per board. List groups items by status and does not support drag. | `#/b/<slug>` |
| Team's projects | Project view | `#/b/<slug>/projects` |
| Issue, opened over the list | Item panel | `…/i/<number>` |
| My issues | My tasks | `#/mine` |
| Favorites | Favorite tasks and projects | `#/favorites`, `#/favorites/projects` |
| A view across teams | All tasks (Unified) | `#/unified` |
| Inbox / Triage: a list and the selected issue | Waiting on you view | `#/waiting`, `#/waiting/b/<board id>/i/<number>` (a link by `<slug>` is accepted) |
| Team settings | Board settings, instructions, members | |

Follow Linear's model where it fits: boards are teams with their own
workflow (statuses), views narrow without leaving the board, filters are
chips in place, and an item opens over its view rather than replacing it.
fleet-board departs where agents need it: a board has **instructions**
(read by agents when they join), items can **wait on** an agent, and
presence shows who is live.

## The top bar

Keep the view name or board title in a compact `h1`. Show the board
slug or view count when space permits. Keep Instructions with its version,
Activity and Members here. The local heading has no global controls except
Open navigation on narrow screens. Keep item breadcrumbs in the item page.

My Activity shows the signed-in viewer's own actions across readable
boards. It opens in the same side panel as board Activity. Board chips
identify where actions occurred. Item links use the item's current
location. Boards, Projects and action types narrow the feed. Older reads
the next page. Window focus refreshes the feed. Escape closes the innermost
control first. Closing the panel returns focus to the chip or the narrow opener.

The top bar never recreates navigation the left nav already gives, and
never adds a speculative utility. A view's own actions (New task, filters,
sort) go in its toolbar, not the top bar.

## Board picker

A list of boards the viewer can read, with "Unified" first. One row per
board: its name, its slug in mono, nothing else that does not help choose.
An empty picker says why (no boards yet) and what to run
([feedback](feedback.md#empty-states)).

## Left nav

Use one landmark named “Boards and views”. The brand links to the board
picker. Then show Inbox, My tasks, Waiting on me, All tasks and Find PR
when available. Inbox opens its panel. Waiting on me links to the Waiting
view when supported. The small triangle after its label opens the quick
list. The count stays at the right. Find PR searches across boards.
Show Favorites after Find PR and before Boards when the
star is available and the daemon offers `query` and `query_items`. Mark
the link current in both segments until a full item page opens. Do not show
a count.

Boards lists readable boards in daemon order. The group and each board
have independent disclosure triangles after their labels. A board contains
Tasks, Projects and Settings. Mark the accepted destination with
`aria-current="page"`.
If a board read fails, keep global actions available and offer Retry.

Preferences, identity and connection state belong at the bottom. The
identity opens My Activity only with `activity.filters`. A signed-out
viewer gets sign-in help instead.

### Navigation state model

| State | At least 900 px | Below 900 px |
| --- | --- | --- |
| Every app view, including loading, errors and missing items | Show the rail | Show Open navigation |
| Full task or project page | Keep the same rail | Keep the same drawer opener |
| Session check or sign-in gate | No rail | No opener |

Keep the landmark, fixed links and footer usable while the board tree
loads or shows an error. Show Retry in the tree's place. On a phone,
keep the same opener when the view finishes loading.

On a full page, expand Boards and the item's board. Mark the board and
its Tasks or Projects link, even if the item came from another list.
Keep the other sections open and preserve the scroll position. On return,
mark the original view again. A peek or a Waiting pane keeps its view current.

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
layout or filters. List layout has no drag. Closing a peek keeps focus on
another control in the view. When focus is lost or is on the opener's
wrapper, the view reveals or restores focus to the matching row or the
layout control. Like a Linear view across
teams, each board keeps its own workflow; the departure is that the order
within a category is fixed (priority, then board, then rank), since rank is
per board. Wording and keys match the board view.

## My tasks

`#/mine` uses Unified with a fixed owner scope. Show only tasks whose
current owner ID matches the viewer. Include Done and all other statuses.
Start with every readable board. Boards and Board/List choices are
independent of All tasks. Keep search, label, PR and stale filters. Add
status category or board-specific status, and priority. Combine filters
with AND. Clear filters keeps ownership and board choice. All boards
resets only the latter. A plus sign means more pages may contain matches.

## Favorites

Like Linear, the task and project headers have a star. Show it only for
a signed-in viewer with a private inbox when the daemon offers
`favorites.v1`, `list_favorites`, `favorite` and `unfavorite`. Select it or
press `Alt+F` to add or remove the item. The tooltip shows the shortcut.
A filled star means the item is a favorite. An outline means it is not.
Disable the star and omit `aria-pressed` until the daemon confirms the
initial state. Show Retry if the read fails. A viewer needs read access,
not board membership. A private change refreshes both the star and the
view. It does not change the unread count.

Unlike Linear, Favorites has separate Tasks and Projects segments because
the daemon queries one kind at a time. Tasks opens first. Each segment
keeps its own board selection and Board or List layout. Press `v` to switch
layouts. Board shows the six Unified categories. List can group by status
category or board. Order each group by Priority or Recent activity.

Only the daemon decides which items are favorites. Show the number of
visible matches and the group total separately. Keep Load more available
even when search, label, PR or stale filters hide all loaded items.
Keep a readable item open when the viewer removes its star. Preserve the
segment, search, project tab and attachment when the address changes.

## Waiting on you view

The items whose question waits on the viewer, from every board, in one
list on the left (about 360 px, with its own scroll), and the selected item
in the main panel (the item panel's `pane` layout). The rail's "Waiting
on me" link opens this view. The triangle after the label opens the quick
view.

- **Rows** show the title (one line, with an ellipsis), the ID in mono, who
  asked, the age and the viewer's question preview. Structured waits show
  "N questions" and the headers when loaded, not the Markdown source. The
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
  wide or less. The task page uses the same rule for its content width.
- **Project tabs** change the content of the pane. The waiting address,
  selected row and list scroll stay in place.
- **Below 768 px of view width** there is one column: the list, or the selected item.
  Back or Esc returns to the list, also while the address shows an item the
  pane cannot open (loading, failed, or not waiting on the viewer).
- **Departs from Linear:** the list holds waits on the viewer, not all
  notifications (the inbox stays separate), and the panel header has no
  Accept, Decline or Snooze: the wait's own form answers it.

## Item panel

The panel opens beside the columns and keeps them visible. Esc, Close or
Back closes it. Focus stays on a control in the underlying view while that
control is still on the page. Otherwise focus returns to the card. Order,
top to bottom:

1. **Header**: the ref in mono, the title (`--text-xl`, 450, wraps in
   full), the panel's actions at the end ([buttons](buttons.md)), Close
   last.
2. **What needs a decision**: a wait on you with its quick reply, an owner
   conflict, a refused write. Never below the fold.
3. **Properties** as value rows. Labels wrap below.
   A task's Board row opens Move to board for members. A project's Board
   row links to the Projects view.
4. **Description**, rendered markdown, with Edit.
5. **Sub-tasks** (tasks only; Linear's sub-issue block): a
   collapsible header with a progress ring and done/total, the child tasks
   ordered by status category and then by rank in their column (each
   property its own picker), "Hide done" (per viewer), and an inline "Add
   sub-task" that stays open for the next one. A new sub-task takes the
   parent's project and priority, never its labels; pasting several lines
   asks before it creates several. A card shows `done/total`.
6. **Right column**: pull requests first, then Properties, Labels, Project,
   Parent, Subscribers, Blocked by, Blocks, Related, duplicate groups, Fields
   and Links as applicable. Lists show five entries with Show more. Open
   blockers come first. Rows use icons and plain text, with write controls
   revealed on hover or focus and visible on touch. Task references preview
   facts already loaded. More actions opens add forms and offers copy actions.
   Project Progress and Assignees follow the shared sections.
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

The viewer's settings today are Preferences in the rail (stored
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
