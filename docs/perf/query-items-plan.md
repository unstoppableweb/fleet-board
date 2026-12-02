# `query_items`: query plans (SQLite)

This note records how the SQLite store runs `query_items` and `facet_counts` (PRs B, C, D, E and G). PR B added the list shapes. PR C added grouping and `facet_counts`. PR G added the small set. The note shows the `EXPLAIN QUERY PLAN` output for typical shapes and for each keyed order. `docs/perf/query-items-bench.md` has the benchmark.

## Method

- **Library:** the bundled SQLite of `libsqlite3-sys` 0.39.1 (SQLite 3.54.1), through `rusqlite`.
- **Data:** a scratch fixture with 3 boards, 3 statuses each (queued, active, done) and 900 tasks. Every fifth task has each priority. Every fourth task has an owner. Every sixth task has the label `bug`.
- **Statistics:** none. The store never runs `ANALYZE`, so these are the plans that production uses.
- **Statements:** the store's own SQL for each shape, read from the compile, with each parameter bound to `NULL`. The plan does not depend on the values.
- **PR C plans:** read on an empty store at schema 29 (no statistics), with each parameter bound to `NULL`. The PR C statements list 12 statuses (two boards with the default statuses).
- **Schema 40:** the grouping and facet plans below are read again at schema 40, on an empty store, with each parameter bound to `NULL` and 12 statuses. Each count still reads only an index, as at schema 39.

## How the store runs a query

- **Keyed orders** (`priority`, `created`, `updated`, `status_changed`, `title`, `completed`) are one statement: `WHERE kind=? [AND board_id IN (…)] AND <filter> [AND <keyset>] ORDER BY <key>, id LIMIT n+1`.
  - The keyset predicate is one row-value comparison, for example `(updated_at,id)<(?,?)`. SQLite reads it as an index range.
  - SQLite reads no index range for a row value with a collation. So `title` also bounds its first key alone: `title COLLATE NOCASE>=? AND (title COLLATE NOCASE,id)>(?,?)`. The page then seeks to its token.
  - `completed` puts the cards that are not complete last, in both directions. One key with mixed directions has no index range. So `completed` reads two ranges of one index: first the complete cards, by `(completed_at, id)`, then the cards that are not complete (`completed_at IS NULL`), by `id`. The second statement runs only when the first one gives fewer than `limit + 1` cards. The token keeps its three values: `[not complete, completed_at or 0, id]`.
- **`rank` and `unified`** walk segments. A segment is one status (for `unified`, one priority of one status). The conditions on the status alone (`status`, `status-category`, `board`) select the segments from `statuses`. The other conditions filter the rows of each segment. This is the walk that `get_unified_column` always did.
  - `unified` skips a priority level that the filter's terms on the priority alone reject (PR C). For example, `priority>=high` reads only the urgent and high segments. Before, the walk read every row of the other levels and rejected each one.
- **The small set** (PR G): when a condition with an index matches 1,000 index entries or fewer, the page reads only those rows and sorts them. See "The small set" below.
- **Priority predicates** compile to `+items.priority` when the order is not `priority`. The unary `+` keeps the predicate out of SQLite's index choice. Without it, SQLite reads the priority range from `items_kind_priority` and sorts every match in a temporary B-tree before the first page. A count statement (a grouping or a facet) walks no order. So when every term of the count is on the status or on the priority, it compiles the priority without the `+`, and a count with `priority>=high` seeks on `(status_id, priority)`. It then reads only those priorities of each status. A count with another condition (a project, a parent, an owner, a label) keeps the `+`, so SQLite can still choose that condition's own index (#195, R1-D01).
- **Title text** calls `board_title_contains(title, ?)`, a function the store registers on its read connections. It applies #27's criterion (`TitleQuery::matches`, Unicode lower case). It can use no index.

## The time budget

A page holds a read connection while it runs. So one page can use the store for at most `QUERY_PAGE_BUDGET_MS` (500 ms). The deadline starts when the store call starts:

- **Permits:** a page first gets one of 2 query permits, then one of the 4 read connections. Budgeted pages can never hold all of the read connections, so the other reads always get one. The waits for both permits count against the budget.
- **One snapshot:** `query_items_in_scope` reads the catalog, calls the daemon's resolver and runs the page in one read transaction, under the same deadline.
- **The progress handler:** SQLite calls it every 1,000 virtual-machine steps on the page's connection. After the deadline, the handler stops the statement (`SQLITE_INTERRUPT`).
- **Explicit checks:** the page also checks the deadline at each of these points. So many short statements, or a slow decode, cannot go past the budget either.
  - after the catalog read
  - before the statement of a keyed order
  - before each of the two `completed` ranges
  - before each segment statement of `rank` and `unified`
  - before each count of the small-set probe, and before each small-set statement
  - after its work (the statements and the card decode)
  - after the commit, and again in the async caller when the result comes back
- **Lock waits:** during the page, a busy handler replaces the busy timeout of the connection. At each call, it reads the clock. It sleeps 1 ms to 20 ms, never past the deadline, and at the deadline it stops the wait. So a lock wait that starts late in the page also stops at the deadline.
- **The errors:** a stop during the page's work fails as `StoreError::QueryBudget`, which the daemon sends as `unavailable` (retryable) with `details.reason: "query_budget"`. The message tells the caller to narrow the filter or the scope. A stop in the wait for a query permit or a read connection fails as `StoreError::QueryBusy`, which the daemon sends as `unavailable` (retryable) with `details.reason: "query_busy"`. The page never ran, so the message tells the caller to send the same request again after a short wait.
- **Clean connections:** a guard removes the handlers and puts the usual busy timeout (5 s) back when the page ends. It does this also after an error or a panic. The guard first disarms the progress handler, so a handler that stays after a failed removal never stops a statement.

These committed tests force the bounds:

- `query_budget_stops_at_each_check_and_leaves_every_connection_clean`: each check (the commit too, the small-set probe and the small-set read), the progress handler and the clean connections.
- `query_budget_ends_a_late_lock_wait_at_the_deadline`: a real lock wait that starts 700 ms into a 1,000 ms budget. A WAL reader of the main database cannot be blocked while the pool holds its shared locks. So the test attaches a second database in rollback mode to each reader, and a blocker holds an exclusive lock on it.
- `budgeted_pages_leave_read_connections_for_other_reads`: the permits, and `QueryBusy` for a stop in the wait for a query permit or a read connection.
- `query_items_scope_reads_no_board_record`: an authorizer records each column that the catalog read and the page's scope check read. No statement reads `boards.data`.

## Catalog reads

The catalog read selects only the columns that the catalog holds. It decodes no board, status or label record. The plans:

```text
board exists (page scope):  SEARCH boards USING COVERING INDEX sqlite_autoindex_boards_1 (id=?)
board by id:                SEARCH boards USING INDEX sqlite_autoindex_boards_1 (id=?)
board by slug or alias:     SEARCH boards USING INDEX sqlite_autoindex_boards_1 (id=?)
                            SCALAR SUBQUERY 1: SEARCH boards USING INDEX sqlite_autoindex_boards_2 (slug=?)
                            SCALAR SUBQUERY 2: SEARCH board_aliases USING PRIMARY KEY (slug=?)
statuses of a board:        SEARCH statuses USING INDEX statuses_order (board_id=? AND kind=?)
labels of a board:          SEARCH labels USING INDEX sqlite_autoindex_labels_2 (board_id=?)
```

On a scratch fixture with 20 boards (each with about 10 KB of instructions and 10 labels), the bytes that the reads load:

| Table | Before (`data`, decoded) | After (catalog columns) |
|---|---|---|
| `boards` | 209,410 | 800 (`id`, `slug`). The scope check: 0 |
| `statuses` | 32,640 | 8,140 (`id`, `name`) |
| `labels` | 89,600 | 7,400 (`id`, `name`, `group_id`) |

## Migration `0030` indexes

| Index | Serves |
|---|---|
| `items_kind_updated (kind, updated_at, id)` | `updated` across boards |
| `items_board_kind_updated (board_id, kind, updated_at, id)` | `updated` on one board |
| `items_kind_created (kind, created_at, id)` | `created` across boards |
| `items_board_kind_created (board_id, kind, created_at, id)` | `created` on one board |
| `items_kind_priority (kind, priority, id)` | `priority` across boards |
| `items_created_by (created_by)` | `creator:` |

`rank` uses `items_column (status_id, rank, id)` and `unified` uses `items_status_priority (status_id, priority, rank, id)`. Both are older indexes.

## Migration `0031` indexes

| Index | Serves |
|---|---|
| `items_kind_title (kind, title COLLATE NOCASE, id)` | `title` across boards |
| `items_board_kind_title (board_id, kind, title COLLATE NOCASE, id)` | `title` on one board |
| `items_kind_status_changed (kind, status_changed_at, id)` | `status_changed` across boards |
| `items_board_kind_status_changed (board_id, kind, status_changed_at, id)` | `status_changed` on one board |
| `items_kind_completed (kind, completed_at, id)` | `completed` across boards |
| `items_board_kind_completed (board_id, kind, completed_at, id)` | `completed` on one board |

Without a board-scoped index, a page on one board walks the cross-board index and skips the rows of the other boards. A benchmark smoke run showed the cost: `status_changed_desc` on one board took 0.54 ms at p50 against 0.13 ms across boards, with only 2 boards. So each order has a board-scoped index, as `updated` and `created` have.

## Migration `0037` index

| Index | Serves |
|---|---|
| `items_status_priority_owner (status_id, priority, owner)` | the counts of a grouping or a facet (PR C): by status, category, board, priority or owner, with or without a priority condition. `0040` replaces it (below). |
| `items_board_kind_priority (board_id, kind, priority, id)` | `priority` on one board (Opus N4): the page reads only its board's rows |

## Migration `0040` index

`0040` replaces `items_status_priority_owner` with a wider index. The counts read the same first three columns, so they still read only an index.

| Index | Serves |
|---|---|
| `items_status_priority_owner_rank (status_id, priority, owner, rank, id)` | the counts of a grouping or a facet (as `0037`), and a `unified` page with a filter on one owner or on no owner: each segment seeks on the owner and reads only that owner's rows, in rank order |

## Shape 1: cross-board, filtered, by update time

`priority>=high status-category:active`, every board, `updated_desc`.

```text
SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id),items.updated_at,items.id
FROM items WHERE items.kind=? AND +items.priority>=?
  AND items.status_id IN (SELECT id FROM statuses WHERE category IN (?))
  [AND (items.updated_at,items.id)<(?,?)]
ORDER BY items.updated_at DESC,items.id DESC LIMIT ?
```

First page:

```text
SEARCH items USING INDEX items_kind_updated (kind=?)
LIST SUBQUERY 2
  SEARCH statuses USING COVERING INDEX statuses_category (category=?)
  CREATE BLOOM FILTER
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
```

Later pages:

```text
SEARCH items USING INDEX items_kind_updated (kind=? AND (updated_at,id)<(?,?))
LIST SUBQUERY 2
  SEARCH statuses USING COVERING INDEX statuses_category (category=?)
  CREATE BLOOM FILTER
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
```

The page reads the order index backward from the token and stops at `limit + 1` matches. There is no sort. The category becomes a list of status ids, read once.

## Shape 2: one board, by rank, owner filter

`owner:@me`, one board, `rank`.

```text
SELECT b.slug,b.id,s.position,s.id,s.category,s.name FROM statuses s JOIN boards b ON b.id=s.board_id
WHERE s.kind=? AND s.board_id IN (?) ORDER BY b.slug COLLATE BINARY,b.id,s.position,s.id

SEARCH b USING INDEX sqlite_autoindex_boards_1 (id=?)
SEARCH s USING INDEX statuses_order (board_id=? AND kind=?)
```

Then, for each status from the token:

```text
SELECT card FROM items INDEXED BY items_column
WHERE items.status_id=? AND (items.rank,items.id)>(?,?) AND items.owner IN (?)
ORDER BY items.rank,items.id LIMIT ?

SEARCH items USING INDEX items_column (status_id=? AND (rank,id)>(?,?))
```

The board's columns, top to bottom, each one index range. The owner condition filters the rows of the range.

This is the plan for an owner with more than 1,000 tasks. In this fixture the owner has 225 tasks, so since PR G the page reads the small set (see "The small set").

## Shape 3: the unified column

`status-category:active`, every board, `unified`. This is `get_unified_column`.

```text
SELECT b.slug,b.id,s.position,s.id,s.category,s.name FROM statuses s JOIN boards b ON b.id=s.board_id
WHERE s.kind=? AND s.category IN (?) ORDER BY b.slug COLLATE BINARY,b.id,s.position,s.id

SEARCH s USING INDEX statuses_category (category=?)
SEARCH b USING INDEX sqlite_autoindex_boards_1 (id=?)
USE TEMP B-TREE FOR ORDER BY
```

Then, for each (priority, status) segment from the token:

```text
SELECT card FROM items INDEXED BY items_status_priority
WHERE items.status_id=? AND items.priority=? AND (items.rank,items.id)>(?,?)
ORDER BY items.rank,items.id LIMIT ?

SEARCH items USING INDEX items_status_priority (status_id=? AND priority=? AND (rank,id)>(?,?))
```

The category condition is on the status alone, so it selects the segments and is not repeated per row. The only sort is of the status list (boards × statuses rows, never items). The plan is the same as before PR B.

## Shape 4: one board, by creation time, label and status filter

`label:bug -status:Done`, one board, `created_desc`.

```text
SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id),items.created_at,items.id
FROM items WHERE items.kind=? AND items.board_id IN (?)
  AND EXISTS(SELECT 1 FROM item_labels t WHERE t.item_id=items.id AND t.label_id IN (?))
  AND (items.status_id IS NULL OR items.status_id NOT IN (?,?,?))
ORDER BY items.created_at DESC,items.id DESC LIMIT ?

SEARCH items USING INDEX items_board_kind_created (board_id=? AND kind=?)
SEARCH t EXISTS USING COVERING INDEX sqlite_autoindex_item_labels_1 (item_id=? AND label_id=?)
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
```

The board-scoped order index gives the order, and each label check is one probe of the primary key of `item_labels`.

This is the plan for a label with more than 1,000 index entries. In this fixture `bug` has 150, so since PR G the page reads the small set (see "The small set").

## Also checked: an OR group, by priority

`(owner:@me OR priority:urgent)`, two boards, `priority_desc`. The order is by priority, so the priority condition stays indexable:

```text
SEARCH items USING INDEX items_kind_priority (kind=? AND (priority,id)<(?,?))
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
```

## The `0031` orders

These are the plans of the statements that the store writes, with no filter. The correlated subquery that reads the status category is the same in each plan and is not shown.

`title`, every board:

```text
first page:  SEARCH items USING INDEX items_kind_title (kind=?)
later page:  SEARCH items USING INDEX items_kind_title (kind=? AND title>?)
_desc later: SEARCH items USING INDEX items_kind_title (kind=? AND title<?)
```

`title`, one board:

```text
first page:  SEARCH items USING INDEX items_board_kind_title (board_id=? AND kind=?)
later page:  SEARCH items USING INDEX items_board_kind_title (board_id=? AND kind=? AND title>?)
_desc later: SEARCH items USING INDEX items_board_kind_title (board_id=? AND kind=? AND title<?)
```

`status_changed_desc`:

```text
every board, first page: SEARCH items USING INDEX items_kind_status_changed (kind=?)
every board, later page: SEARCH items USING INDEX items_kind_status_changed (kind=? AND (status_changed_at,id)<(?,?))
one board, first page:   SEARCH items USING INDEX items_board_kind_status_changed (board_id=? AND kind=?)
one board, later page:   SEARCH items USING INDEX items_board_kind_status_changed (board_id=? AND kind=? AND (status_changed_at,id)<(?,?))
```

`completed_desc`, every board. The first range has `completed_at IS NOT NULL` only on the first page. With a token, the row value is never true for a NULL `completed_at`, and without the extra term SQLite picks the board-scoped index for one board.

```text
complete, first page:     SEARCH items USING INDEX items_kind_completed (kind=? AND completed_at>?)
complete, later page:     SEARCH items USING INDEX items_kind_completed (kind=? AND (completed_at,id)<(?,?))
not complete, first page: SEARCH items USING INDEX items_kind_completed (kind=? AND completed_at=?)
not complete, later page: SEARCH items USING INDEX items_kind_completed (kind=? AND completed_at=? AND id<?)
```

`completed_desc`, one board:

```text
complete, first page:     SEARCH items USING INDEX items_board_kind_completed (board_id=? AND kind=? AND completed_at>?)
complete, later page:     SEARCH items USING INDEX items_board_kind_completed (board_id=? AND kind=? AND (completed_at,id)<(?,?))
not complete, first page: SEARCH items USING INDEX items_board_kind_completed (board_id=? AND kind=? AND completed_at=?)
not complete, later page: SEARCH items USING INDEX items_board_kind_completed (board_id=? AND kind=? AND completed_at=? AND id<?)
```

The ascending orders read the same indexes forward. No plan has `USE TEMP B-TREE FOR ORDER BY`. Each later page starts at its token.

## `priority_desc` on one board

`priority` has no board-scoped index. On one board, SQLite walks the cross-board index and checks the board of each row. It does not sort:

```text
first page: SEARCH items USING INDEX items_kind_priority (kind=?)
later page: SEARCH items USING INDEX items_kind_priority (kind=? AND (priority,id)<(?,?))
```

So a page on one board of N boards of equal size reads about N times the rows of its page. At 10 boards and 51 rows, that is about 510 index rows. The benchmark row `priority_desc, one board` measures it.
## Grouping and facet counts (PR C)

A grouped `query_items` and `facet_counts` run in one read transaction. The daemon's catalog read and name resolution are in that transaction too. The read has the time budget and the query permit of one page. It checks the deadline before each count statement and before each group's first page. The steps:

1. **The statuses.** The segment query above lists the statuses that the conditions on the status alone allow. It also gives the status names and board slugs for the group names.
2. **The counts.** One statement counts every group of one level over those statuses: `SELECT key, COUNT(*) FROM items WHERE status_id IN (…) AND <other conditions> GROUP BY key`. A sub-grouping adds one statement for the pairs. The store folds the counts by status into the counts by category and by board.
3. **The names.** Owners, labels, projects and parents get their names from one lookup by id (at most 500 ids in each statement).
4. **The pages.** Each non-empty group's first page is the list query of PR B with the group's condition added, for example `items.owner IN (?)`. An empty group reads no page.

`facet_counts` runs step 1 and step 2 with the filter without its terms on the property. Then it counts the full filter and the scope with one statement each: `SELECT COUNT(*) FROM items WHERE status_id IN (…) [AND <conditions>]`.

### Counts by status, category or board

```text
SELECT items.status_id,COUNT(*) FROM items WHERE items.status_id IN (?,…) GROUP BY 1

SEARCH items USING COVERING INDEX items_status_priority (status_id=?)
```

One index range for each status. The count reads no table row and needs no sort.

### Counts by owner, with `priority>=high`

```text
SELECT items.owner,COUNT(*) FROM items WHERE items.status_id IN (?,…) AND items.priority>=? GROUP BY 1

SEARCH items USING COVERING INDEX items_status_priority_owner_rank (status_id=? AND priority>?)
USE TEMP B-TREE FOR GROUP BY
```

The count seeks on the priority: it reads only the high and urgent entries of each status. Before #135, the count compiled `+items.priority` and read the whole status range (`(status_id=?)`). The index covers the owner and the priority, so the count reads no table row. The sort is over the counted index entries, in memory. A count by priority reads `items_status_priority` in the same way (`COVERING INDEX items_status_priority (status_id=?)`, then `USE TEMP B-TREE FOR GROUP BY`).

### Counts by label group

```text
SELECT g0.label_id,COUNT(*) FROM items
  LEFT JOIN item_labels g0 ON g0.item_id=items.id AND g0.label_id IN (?,…)
WHERE items.status_id IN (?,…) GROUP BY 1

SEARCH items USING COVERING INDEX items_status_priority_owner_rank (status_id=?)
SEARCH g0 USING COVERING INDEX sqlite_autoindex_item_labels_1 (item_id=? AND label_id=?) LEFT-JOIN
USE TEMP B-TREE FOR GROUP BY
```

One probe of `item_labels` for each card and member label. A card without a member label gives one row with a `NULL` label, which is the `none` group.

### Pairs: owner, then label group

```text
SELECT items.owner,g1.label_id,COUNT(*) FROM items
  LEFT JOIN item_labels g1 ON g1.item_id=items.id AND g1.label_id IN (?,…)
WHERE items.status_id IN (?,…) AND items.priority>=? GROUP BY 1,2

SEARCH items USING COVERING INDEX items_status_priority_owner_rank (status_id=? AND priority>?)
SEARCH g1 USING COVERING INDEX sqlite_autoindex_item_labels_1 (item_id=? AND label_id=?) LEFT-JOIN
USE TEMP B-TREE FOR GROUP BY
```

The join needs `items.id`. Since `0040`, the index holds it, so the count reads no table row. Before `0040`, `items_status_priority_owner` did not hold it, and the count read each table row.

### Counts by project or parent

```text
SELECT items.project_id,COUNT(*) FROM items WHERE items.status_id IN (?,…) GROUP BY 1

SEARCH items USING INDEX items_status_priority_owner_rank (status_id=?)
USE TEMP B-TREE FOR GROUP BY
```

No index holds the project or the parent with the status, so the count reads each table row (see "Known limits").

### Facet totals

```text
SELECT COUNT(*) FROM items WHERE items.status_id IN (?,…) AND items.priority>=?

SEARCH items USING COVERING INDEX items_status_priority_owner_rank (status_id=? AND priority>?)
```

### A group's first page

The owner group of a `unified` query with `priority>=high`, for each (priority, status) segment that the walk does not skip. Since `0040`, the walk seeks on the owner:

```text
SELECT card FROM items INDEXED BY items_status_priority_owner_rank
WHERE items.status_id=? AND items.priority=? AND items.owner=? AND (items.rank,items.id)>(?,?)
  AND +items.priority>=?
ORDER BY items.rank,items.id LIMIT ?

SEARCH items USING INDEX items_status_priority_owner_rank (status_id=? AND priority=? AND owner=? AND (rank,id)>(?,?))
```

The `none` group has `items.owner IS NULL` in place of `items.owner=?`, with the same seek (SQLite writes it as `owner=?`). Neither plan sorts. The seek holds the filter's owner condition, so the residual filter leaves that condition out and the walk binds the owner once. The rows do not change. Any `unified` page with a top-level filter on one owner (`owner:@name`, `owner:none`) uses this seek, not only a group page.

Before `0040`, the owner was not in the seek:

```text
SEARCH items USING INDEX items_status_priority (status_id=? AND priority=? AND (rank,id)>(?,?))
```

The walk read every owner's rows in rank order and rejected the others. With 11 owner groups of equal size, a group's page read about 11 times the rows of its page. The benchmark rows `group owner, all boards, priority>=high, unified` and `owner:@bench-agent-00 priority>=high, unified` measure it.

The same group in the `created` order:

```text
SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id),items.created_at,items.id
FROM items WHERE items.kind=? AND +items.priority>=? AND items.owner IN (?)
ORDER BY items.created_at,items.id LIMIT ?

SEARCH items USING INDEX items_kind_created (kind=?)
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
```

A group of a status, category or board adds a condition on the status alone. In the `rank` and `unified` orders, that condition selects the group's segments, so the page reads only the group's own columns.

### Names

```text
SELECT id,name FROM agents WHERE id IN (?,…)
SEARCH agents USING INDEX sqlite_autoindex_agents_1 (id=?)

SELECT i.id,i.title,b.slug,b.id,i.number FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id IN (?,…)
SEARCH i USING INDEX sqlite_autoindex_items_1 (id=?)
SEARCH b USING INDEX sqlite_autoindex_boards_1 (id=?)
```

## The small set

PR G adds this path for selective filters. The plans are from the scratch fixture above, with the `0031` indexes.

**The candidates.** Only a condition of the top-level AND can select the rows, because every match satisfies it:

| Condition | Index |
|---|---|
| `owner` with `is`, `any_of` or a prefix | `items_owner (owner)` |
| `creator` with the same operators | `items_created_by (created_by)` |
| `parent` with the same operators | `items_parent (parent_id)` |
| `project` with the same operators | `items_project (project_id)` |
| `label` with `includes_any` (the union of its labels) or `includes_all` (each group of the condition) | `item_labels_label (label_id, item_id)` |

A negated condition, `empty`, and a condition in an OR group are not candidates.

**The probe.** The probe uses one order: the filter's terms in order, and inside an `includes_all` condition its label groups in order. For each candidate, the page counts the index entries, but reads at most `QUERY_SMALL_SET_CAP + 1` (1,001). The page counts at most `QUERY_SMALL_SET_PROBES` (8) candidates. A candidate that the bound-value check (`small_set_fits`) skips is not a count, because it reads nothing:

```text
SELECT count(*) FROM (SELECT 1 FROM items INDEXED BY items_owner WHERE owner IN (?) LIMIT ?)
  SEARCH items USING COVERING INDEX items_owner (owner=?)

SELECT count(*) FROM (SELECT 1 FROM item_labels INDEXED BY item_labels_label WHERE label_id IN (?,?) LIMIT ?)
  SEARCH item_labels USING COVERING INDEX item_labels_label (label_id=?)
```

Each condition gives one candidate, but `label` with `includes_all` (`label:a+b+c`) gives one candidate for each of its values. The first candidate with 1,000 entries or fewer selects the page's rows. The page does not look for the smallest candidate. Any candidate under the cap bounds the read to 1,000 rows. Each other count costs up to 1,001 more index entries. The count includes every board and kind, because the read reads each entry of the index. A label driver counts entries, not items, so an item with two of the labels counts two times.

**The counted range.** The read must read only the range that the probe counted. So the `FROM` clause is a subquery that holds only the counted values, and `CROSS JOIN` keeps it as the outer loop. The filter's own conditions then apply to each row. A second condition on the same column cannot become the index range. For example, with `owner:@rare-a,@rare-b,@rare-c owner:@rare-b,@common`, a bare `INDEXED BY items_owner` let SQLite take the shorter second list and walk the common owner's rows. The subquery binds the counted values again, so the bound-value check (`small_set_fits`) counts them.

**A keyed order.** The statement does not change, except for its `FROM` clause. The same key, the same keyset predicate and the same token. `completed` keeps its two ranges.

```text
SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id),items.updated_at,items.id
FROM (SELECT rowid AS small_row FROM items INDEXED BY items_owner WHERE owner IN (?)) small
  CROSS JOIN items ON items.rowid=small.small_row
WHERE items.kind=? AND items.owner IN (?)
  [AND (items.updated_at,items.id)<(?,?)]
ORDER BY items.updated_at DESC,items.id DESC LIMIT ?

SEARCH items USING COVERING INDEX items_owner (owner=?)
SEARCH items USING INTEGER PRIMARY KEY (rowid=?)
CORRELATED SCALAR SUBQUERY 1
  SEARCH statuses USING INDEX sqlite_autoindex_statuses_1 (id=?)
USE TEMP B-TREE FOR ORDER BY
```

SQLite moves the subquery into the main query. The first search uses only the counted values.

`title` (with its seek term) and each `completed` range have the same plan.

**`unified`.** One statement joins the status and the board of each row and sorts by the walk's full key. Only the walk's priorities (4 to -1) can match. The token is the walk's token: `[priority, slug, board, position, status, rank, id]`.

```text
SELECT items.card,s.category,items.priority,b.slug,b.id,s.position,s.id,items.rank,items.id
FROM (SELECT rowid AS small_row FROM items INDEXED BY items_owner WHERE owner IN (?)) small
  CROSS JOIN items ON items.rowid=small.small_row
  CROSS JOIN statuses s ON s.id=items.status_id CROSS JOIN boards b ON b.id=s.board_id
WHERE s.kind=? AND items.owner IN (?) AND items.priority IN (4,3,2,1,0,-1)
  [AND (-items.priority,b.slug COLLATE BINARY,b.id,s.position,s.id,items.rank,items.id)>(?,?,?,?,?,?,?)]
ORDER BY -items.priority,b.slug COLLATE BINARY,b.id,s.position,s.id,items.rank,items.id LIMIT ?

SEARCH items USING COVERING INDEX items_owner (owner=?)
SEARCH items USING INTEGER PRIMARY KEY (rowid=?)
SEARCH s USING INDEX sqlite_autoindex_statuses_1 (id=?)
SEARCH b USING INDEX sqlite_autoindex_boards_1 (id=?)
USE TEMP B-TREE FOR ORDER BY
```

The conditions on the status alone apply to `s`, as in the walk. `b.slug` has the `NOCASE` collation in its table, so the key names `BINARY`, the walk's collation.

**`rank`** (one board) has the same form, with `s.board_id IN (?)` and the key `(s.position, s.id, items.rank, items.id)`. The token is `["rank", position, status, rank, id]`.

**A label driver.** The label rows are the outer loop (`CROSS JOIN`), and `DISTINCT` reads an item with two of the labels one time:

```text
FROM (SELECT DISTINCT item_id FROM item_labels INDEXED BY item_labels_label WHERE label_id IN (?,?)) small
  CROSS JOIN items ON items.id=small.item_id ...

CO-ROUTINE small
  SEARCH item_labels USING COVERING INDEX item_labels_label (label_id=?)
  USE TEMP B-TREE FOR DISTINCT
SCAN small
SEARCH items USING INDEX sqlite_autoindex_items_1 (id=?)
```

**The same pages.** Each path sorts by the same full key. Each path compares a token as one row value of that key. So a token of one path continues in the other. The committed tests:

- `query_items_small_set_contract` (conformance, every backend): a rare owner, a rare creator, a rare label, each also with other conditions, and an OR group. In each order and page size, the ids are the model's. The pages and tokens are the same as for the same filter in an OR group, which reads the usual way. Pages that change between the two filters at each token give the same ids.
- `the_probe_counts_at_most_eight_candidates` (SQLite): a size cap of 4 and 9 candidates. The first 8 each have 16 entries, and the 9th has 3. Each page counts 8 candidates and reads no small set. The pages and tokens are the same as for the filter in OR groups, in `updated_desc`, `unified` and `rank`.
- `a_small_set_reads_only_the_counted_range` (SQLite): `owner:@rare-a,@rare-b,@rare-c owner:@rare-b,@common`, with 400 tasks of the common owner. A trace callback adds the virtual-machine steps of each read statement. In a keyed order, `unified` and `rank`, the read must use at most two times the steps of the rare list alone. Before the fix it used about 3,700 steps against about 200.
- `query_items_paging_race_contract` (conformance, every backend): the write batches between pages also land on small-set reads. They also land on changes between the small set and the usual read, in both directions.
- `query_small_set_cap_boundary_gives_the_same_pages` (SQLite): a cap of 6. With 6 matches the pages read the small set, and with 7 they read the walk or the keyed range (the probe's steps show it). Both give the same pages and tokens as the OR group, with no skipped and no repeated row. The cap changes at each page, so a token of each path continues in the other.

## Known limits

- **A selective filter that no small set serves** reads the order index until it has a page. When few cards match, a page can read many rows. For example, `subscriber:@me` with `updated_desc` across boards walks `items_kind_updated (kind=?)` and checks each row. The time budget bounds this work. These selective filters get no small set:
  - a condition with no index (`subscriber`, `waiting_on`, `mentioned`, `field`, `pr`, `repo`, title text)
  - a negated condition, or an indexed condition in an OR group
  - an indexed condition with more than 1,000 entries over every board and kind. Few of them can be in the scope or match the other conditions. For example, an owner with 5,000 tasks, on one board of 50 boards.
- **The probe's cost:** each count reads up to 1,001 index entries. A filter can have many candidates: up to 32 conditions, and a `label` condition with `includes_all` gives one candidate for each of its values. But the page counts at most 8 candidates (`QUERY_SMALL_SET_PROBES`). So the probe reads at most about 8,008 index entries before it uses the walk. A small candidate after the 8th count is never counted, so such a filter uses the walk. The order of the terms gives no selectivity guarantee: the store does not reorder them. So put the most selective term first.
- **Several boards** with `board_id IN (…)` use the cross-board order index and filter by board per row. One board uses the board-scoped index, except for `priority` (see "`priority_desc` on one board").
- **Rank and unified segments** read every row of a segment that the filter rejects. A selective filter over a large column reads the column, when no small set serves the filter. The time budget bounds this work too.
- **Ties on `title`:** the seek goes to the first card with the token's title. A later page then reads the cards with the same title before the token. Many cards with one title make that range long.
- **A large scope:** a status or label name resolves to one id per board in scope. One statement binds at most 16,000 values. A filter past that is `invalid_request`.
- **Counts by project or parent**, and the pairs of a label group with another key, read one table row for each counted card. Add a covering index when a view groups by one of them by default.
- **A group's page** reads the rows that the group's condition rejects, as a filtered list does. A small group in a large scope can read many rows before it fills its page or ends.
- **A grouped request** runs one page query for each non-empty group: at most 100 groups, or 400 sub-groups with a sub-grouping. It decodes at most `limit` cards for each of them.
