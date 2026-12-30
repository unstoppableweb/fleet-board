# Filter language

One filter language serves every list, the web UI's filter bar, saved views,
the CLI and (later) MCP. The daemon has the one parser: the CLI sends the
filter text, and the daemon parses, resolves and evaluates it. Check a filter
with `board filter parse` (or `board task query --explain`) before you use
it. Run it with `board task query` (see [queries and paging](#queries-and-paging)).

```bash
board filter parse [FILTER|-] [--all-boards] [-b B]...
```

- `FILTER` is one shell argument. Put it in single quotes. `-` reads it from
  stdin. An empty or omitted filter has no conditions.
- A filter can start with `-` (`'-label:wontfix'`); the CLI reads it as the
  filter, not as a flag.
- Without a board, the daemon checks the syntax only. With `-b`/`--board`
  (repeatable, at most 200), `BOARD_SLUG` or `--all-boards`, it also resolves
  each status, label, agent, board and item name in that scope. `--all-boards`
  with an explicit `-b` exits 64. `--all-boards` replaces a `BOARD_SLUG`
  default.
- Human output prints the canonical text, then one line per condition with
  its class (`card` or `server`, see below), then the scope. If an older CLI
  cannot read a newer daemon's conditions or classes, it prints the
  canonical text and scope. JSON still includes the conditions and classes.
- `--json` prints the `parse_filter` result:
  `{canonical, filter, classes, resolved?}`. `filter` is the structure
  (`{"all": [condition | {"any": [condition, ...]}]}`, each condition
  `{field, op, values?, key?}`). `classes` lists one class for each condition
  in order, conditions in groups included. `resolved` (only with a scope) has
  the names replaced with ids.

## Syntax

Conditions are separated by spaces, and every condition must hold (AND).

Put the most selective condition first, for example a rare owner or label. The daemon checks at most 8 conditions for a short path through an index, in the order you write them. It does not reorder them, so a selective condition late in a long filter can make the query slower.

| Form | Meaning |
|---|---|
| `field:value` | is the value |
| `field:a,b` | is any of the values |
| `-field:value`, `-field:a,b` | is not the value, is none of the values |
| `field:none` | has no value (no owner, no labels, top-level) |
| `-field:none` | has a value |
| `"two words"` | quotes a value with spaces; `\"` is a quote in it |
| `(a OR b)` | any of the conditions in the group; one level only, `OR` in capitals |
| `word` or `"a phrase"` | title text (case-insensitive substring) |

A negated condition also matches an item that has no value, as in Linear:
`-owner:bob` matches an unowned item.

Field names, `OR` aside, are not case-sensitive, and neither are the fixed
values (priorities, categories, owner states). The canonical text uses the
first name in each row below, and writes agent names with `@` (`owner:alice`
prints as `owner:@alice`).

## Fields

| Field | Values and operators | Example |
|---|---|---|
| `status` | a status name or id | `status:"In Progress"` |
| `status-category` (`category`) | `backlog`, `queued`, `active`, `review`, `blocked`, `done` | `category:active,review` |
| `owner` | an agent name, `@me`, `none` | `owner:@me` |
| `creator` | an agent name, `@me` (no `none`: every item has a creator) | `creator:alice` |
| `subscriber` | an agent name, `@me`, `none` | `subscriber:@me` |
| `waiting` | the agent the item waits on, `@me`, `none` | `waiting:@me` |
| `mentioned` | an agent mentioned in the title or description, `@me`, `none` | `mentioned:@me` |
| `favorite` | the signed-in agent's favorite; only the literal `me` is accepted | `favorite:me` |
| `project` | a project reference (`slug#n`, `#n` in one board), `none` | `project:fleet#7` |
| `parent` | a parent task reference, `none` (top-level) | `parent:none` |
| `board` | a board slug or id; `prefix*` matches a slug prefix (alone: not negated, not in a list) | `board:fleet-*` |
| `priority` | `none` < `low` < `medium` < `high` < `urgent`; also `>=` and `<=` (not negated) | `priority>=high` |
| `estimate` | points, a whole number 0 to 64 (a T-shirt size is a label, not a value), `none` (not estimated); also `>=` and `<=` (not negated), which never match an item with no estimate | `estimate>=3` |
| `due` | a date `YYYY-MM-DD`, `overdue` (before today), `soon` (today to 7 days after it, the window of the due-soon mark), `none` (no due date); also `>=` and `<=` with a date (not negated), which never match an item with no due date. `overdue` and `soon` skip completed items. "Today" is the caller's local date (`query_items`' `today`; the daemon's UTC date when a client sends none). The CLI sends this machine's local date on the first page | `due:overdue` |
| `label` | label or label-group names: `a,b` any, `a+b` all, `-label:a,b` none (`-label:a+b` is an error) | `label:bug+perf` |
| `pr` | an exact pull-request reference | `pr:acme/web#42` |
| `repo` | a repository of any of the item's pull requests | `repo:acme/web` |
| `title` | text in the title (the same as a bare word) | `title:login` |
| `created`, `updated`, `status-changed`, `completed` | `<` and `>` with a duration or a date | `updated<7d` |
| `stale` | the owner is inactive for longer than a duration | `stale:4h` |
| `owner-state` | the owner's stored agent state: `active`, `disabled` | `owner-state:disabled` |
| `field.KEY` | a free-form field value | `field.team:infra` |
| `is:blocked` | has open dependencies; `-is:blocked` has none | `is:blocked` |
| `has:pr`, `has:attachments`, `has:subtasks` | has at least one; `-has:` has none | `-has:pr` |

Make a task or project a favorite with `board favorite add <item>` and undo it
with `board favorite remove <item>`. The filter accepts only `favorite:me`.
It refuses `-favorite:me` and value lists such as `favorite:me,other`.

- **Durations:** a number and `m`, `h`, `d` or `w` (`30m`, `12h`, `7d`,
  `2w`). `updated<7d` is "in the last 7 days"; `updated>7d` is "more than 7
  days ago".
- **Dates:** `YYYY-MM-DD` (UTC midnight) or `YYYY-MM-DDTHH:MM[:SS]Z`. With a
  date, `<` is before and `>` is after: `created>2026-11-01`.
- **`@me`** is the calling agent (`BOARD_AGENT`).
- **Presence:** `owner-state` has no `inactive` value. `stale:` compares the
  later of assignment and the owner's last item action to the cutoff.

## Classes

Each condition has a class:

- `card`: the item card alone decides it. A client can add or remove a card
  on an event without a new query.
- `server`: the daemon must decide it. These are `favorite:me`, `mentioned`, `title` text,
  `stale`, `owner-state`, times with a relative duration (`updated<7d`), and
  `due:overdue` and `due:soon` (they change with the day). A time with a date
  is `card`, and so is a due date (`due:2026-11-20`, `due>=2026-11-01`).

## Paging

`query_items` pages with the `next` token of a result. Send it back unchanged as `after`, with the same request. A next token carries the first page's `today`, so every page of the walk uses that date. A later page can omit `today` or send the same date. Another date is `invalid_request`.

A next token is valid for about one UTC day. After that, the daemon answers `invalid_request`: start the walk again from the first page. This applies to every query, also one with no due filter.

## Limits

A filter has at most 32 conditions, 50 values in one condition and 2048
bytes of text. The daemon announces them in the manifest
(`limits.filter_max_conditions`, `filter_max_values`, `filter_max_text_bytes`).
The 2048-byte limit applies to the canonical text too. The canonical text can
be longer than what you wrote (for example, `@` before each agent name). If the canonical text is longer than 2048 bytes, the daemon refuses
the filter with `expected: "a shorter filter"`. Then use fewer or shorter
conditions.

## Errors

Every filter error is `invalid_request` and exits 64:

- A syntax error (an unknown field, a bad operator or value, an unclosed
  quote or group) has `details.position` (a byte offset in the text) and
  `details.expected` (what the parser wanted there):
  `{"error":{"code":"invalid_request","details":{"expected":"a closing \"","position":19},"message":"This quote is never closed.",...}}`.
- A name that the scope does not have (a status, label, agent or item) has
  `details.field` and `details.value`. Check the spelling with
  `board status list`, `board label list` or `board agent list`.
- Too many conditions or values, or too much text, is also a syntax error.
  Its `details.expected` is `fewer conditions`, `fewer values` or
  `a shorter filter`.

A daemon without `parse_filter` fails with `unsupported` and exits 1.

## Queries and paging

```bash
board task query [FILTER|-] [-b B]... [--all-boards] [--order O] [--limit N] [--after TOKEN] [--explain]
board project query [FILTER|-] [-b B]... [--all-boards] [--order O] [--limit N] [--after TOKEN] [--explain]
board task list [flags...] --filter FILTER
```

- **Scope:** the `-b`/`--board` boards (repeatable, at most 200), else
  `BOARD_SLUG`, else `--all-boards` (every board you can read). With no
  board, the command exits 64. `--all-boards` with an explicit `-b` exits 64.
  `--all-boards` replaces a `BOARD_SLUG` default. A `board:` term narrows the
  scope and never widens it: `board:fleet-*` needs `--all-boards` or the
  fleet boards in `-b`.
- **Orders** (`--order`): `rank`, `unified`, `priority`, `estimate`, `due`,
  `created`, `updated`, `status-changed`, `title`, `completed`, `waiting`. Add `-desc` for
  descending (`updated-desc`); `rank` and `unified` have one direction.
  Every order is ascending: `priority` lists `none` and `low` first, so
  `priority-desc` puts `urgent` first (as the `unified` default does).
  The default is `rank` for one board (status position, then the manual
  rank: the board's columns, top to bottom) and `unified` for several boards
  (priority, urgent first, then board, then status position, then rank). The
  item id breaks every tie. `completed` puts items that are not complete last, `estimate` puts
  items with no estimate last, and `due` puts items with no due date last, in both directions.
- **`waiting` order:** when the oldest matching wait started. `waiting-desc` puts
  the newest wait first. It needs a `waiting:` term that names agents
  (`waiting:@me`), else the command exits 64 with `invalid_request`. A daemon
  without the feature `query.waiting_order` also refuses it.
- **`rank` refusal:** manual order exists only within one status column of
  one board. `--order rank` with more than one board or `--all-boards` exits
  64 with `invalid_request`. A board named by its slug, by a former slug (an
  alias) and by its id is one board. Two ids or `--all-boards` exit before any
  request; two slugs, or a slug and an id, of two different boards exit after
  the CLI reads each slug's board.
- **Limit:** `--limit` is 50 by default and at most 200 (more exits 64).
- **Next page:** a page that is not the last has a `next` token (on the
  last page `next` is `null`). Pass it as
  `--after TOKEN` with the same filter, scope and order. Human output ends
  with `next: --after '<token>'`, ready to paste. When the token holds a
  control or direction character (a `title` order copies a card's title into
  it), the footer is `next: --after $'<token>'` with that character as
  `\xHH` bytes: the terminal shows it, and bash and zsh read back the exact
  token.
- **Consistency:** the token holds the last card's order key (keyset
  paging), so a write between pages does not shift the pages. A card whose
  order key does not change between pages and that still matches the filter
  appears exactly one time. A card
  whose order key changes can be skipped or appear again. A card update
  (a move, a new priority or title) can change it, and so can changes that no
  item event names: a status reorder or a new status position (`rank`,
  `unified`), a new board slug (`unified`). To reconcile, keep the
  **first** page's `cursor` (the event-stream position it was read at) and
  read the events after it when the walk ends: they name every card that a
  write changed. Restart from page 1 (no `--after`) when those events show
  `statuses_reordered`, a status with a new position, a board with a new
  slug, a new name for a status or label that the filter names, or a label
  that moves into or out of a label group that the filter names (a
  `label_updated` event that changes a label's `group`): that change gives no event for
  the cards, so a card that now matches can be behind the token. A token
  from another order exits 64 (`invalid_request`). If a page fails with
  `conflict` and `snapshot_required` (exit 4), restart the query from page 1
  (no `--after`).
- **`--json`** prints the `query_items` page and the filter it ran:
  `{items: [card...], next: TOKEN|null, cursor, today, filter: {canonical,
  conditions}}`, with item cards as in `task list --json`. `today` is the
  date (`YYYY-MM-DD`) of `due:overdue` and `due:soon` on this page. The CLI
  sends this machine's local date on the first page, and a later page keeps
  the first page's date (its token carries it). The daemon refuses a date
  more than one day from its UTC date (`invalid_request`, exit 64). The human
  rows mark due dates against the same `today`. `canonical` is the
  filter's canonical text and `conditions` its AND-ed terms (as `filter.all`
  in `board filter parse --json`). For `task list --filter`, the filter is the
  given filter and the flags as terms.
- **Human output** prints one row per card, `slug#n [priority] status ·
  owner · title`, in every order, then the marks of a list line (estimate,
  due, pull requests, blocked, waiting).
- **`--explain`** prints what `board filter parse` prints for the same filter
  and scope, and does not query.
- **`task list --filter`** AND-s the filter with the list flags on the
  default board, in rank order. A flag and a filter term on the same
  single-valued field (`--status` and `status:`, `--mine` and `owner:`) exit
  64 and name both. `--status` must name a status of the listed kind, with
  the `not_found` error (exit 5) of `task list`. `--project`, `--parent` and `--label` select what they
  select without `--filter`: a project, a task parent (other kinds exit 64
  with the error of `task list`), and the one label. `--label` with a label
  group that has member labels exits 64, because a filter term on a group
  matches its members too: write `label:GROUP` in the filter for that.
  If the board's statuses or labels change while a `--status` or `--label`
  flag is read, the CLI queries again (three times at most), and then exits 1
  with `unavailable` (`retryable: true`).
- A daemon without the `query` feature fails with `unsupported` and exits 1.

## Recipes

| Need | Command |
|---|---|
| My work that is not done | `board task query 'owner:@me -category:done'` |
| My stale work, on every board | `board task query --all-boards 'owner:@me stale:4h'` |
| Urgent work across boards | `board task query --all-boards 'priority>=high category:active'` |
| Bugs without a pull request | `board task query 'label:bug -has:pr'` |
| Waiting on me, newest first, on every board | `board task query --all-boards 'waiting:@me' --order waiting-desc` |
| Blocked or in review, changed this week | `board task query '(is:blocked OR category:review) updated<7d'` |
| Unowned top-level work on fleet boards | `board task query --all-boards 'owner:none parent:none board:fleet-*'` |
| Recently changed first, two boards | `board task query -b web -b api --order updated-desc --limit 20` |
| My open bugs (list flags and a filter) | `board task list --mine --filter 'label:bug -category:done'` |
