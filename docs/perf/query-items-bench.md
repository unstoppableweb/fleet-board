# `query_items`: the benchmark (SQLite)

This note records the benchmark of `query_items` pages, grouped `query_items`, `facet_counts` and item writes (PRs C, D, E and F). The fixture has 10,000 tasks on each of 10 boards (100,000 tasks). On it, the target is a **p95 under 50 ms** for a first page, and also for a filtered, grouped first page. The benchmark is the gate for the time budget of a page (`QUERY_PAGE_BUDGET_MS`, 500 ms). A grouped page and the facet counts have the same budget. A call that the budget stops counts in the `stops` column. `docs/perf/query-items-plan.md` has the query plans.

## Method

- **Harness:** `crates/board-store-sqlite/benches/query_items.rs`, a plain binary (`harness = false`). `cargo test` does not build it or run it.
- **Fixture:** the benchmark builds the fixture one time, in a temporary directory, through the `Store` API. The fixture has these properties:
  - `--boards` boards (default 10), each with the default task statuses and `--tasks` tasks (default 10,000).
  - Status: 20 % backlog, 15 % queued, 10 % in progress, 5 % in review, 5 % blocked, 45 % done.
  - Priority: the five levels in turn (`priority>=high` matches 40 %).
  - Owner: ten agents in turn, and no owner for every eleventh task. A rare owner, `bench-rare`, has every 997th task (about 0.1 %).
  - Labels: a label group `area` with four members on each board. Every second task has one member, and every seventh task has `bug`.
  - Due dates: every fourth task has none. The other tasks have a date from 30 days before the bench's "today" (2026-06-01) to 30 days after it. The catalog's `today` is that fixed date, so `due:overdue` and `due:soon` do not change with the clock.
  - Waits: a busy waiter, `bench-agent-01`, waits on 10,000 tasks at most: one task in each block of ten at 10 × 10,000, at a place that moves from block to block, so its waits spread over every priority (`priority>=high` matches about 4,000 of them). The rare agent `bench-rare` waits on every 997th task (task 2, task 999 and so on), a few on each board. A task that both pick goes to the rare agent. So the busy waiter has 9,987 waits at 10 × 3,000 and 9,990 at 10 × 10,000, and the rare agent has 40 and 110. Each wait has its own time.
- **Runs:** each shape runs `--warmup` times (default 20) without a measurement, then `--runs` times (default 200) with one. The benchmark prints the p50, p95, p99 and maximum, in milliseconds, with the nearest-rank method.
- **Scope of a measurement:** one call of `Store::query_items`, `Store::query_groups` or `Store::facet_counts`. It includes the SQL and the decode of every card. It does not include the RPC, the JSON encode of the result or the name resolution of the daemon.
- **Page size:** `--limit` cards (default 50, the default of `query_items`). A grouped shape reads `--limit` cards for each group.
- **Later pages:** the benchmark walks `--depth` pages (default 20) of each order, then measures the next page from that token.
- **Budget stops:** a page that the time budget stops is not an error. Its time counts in the samples, and the `stops` column counts it. When the budget stops a page of the walk to a later-page token, the shape has no samples: its row shows `walk` in the `stops` column.
- **Budget:** `--budget-ms N` sets the page budget (default: the production budget, 500 ms). `--budget-ms 0` stops every page, which checks the stop paths of the harness. A zero budget is spent before the page starts, so most of these stops count as busy stops (`query_busy`).
- **Statistics:** none. The store never runs `ANALYZE`.

## Command

Run it on a quiet machine. The full fixture takes some minutes to build (about 6 ms for each task on the smoke machine).

```bash
cargo bench -p board-store-sqlite --bench query_items
```

A smoke run on a small fixture:

```bash
cargo bench -p board-store-sqlite --bench query_items -- --tasks 1000 --boards 2 --runs 50 --warmup 5 --depth 5
```

The arguments are `--boards N`, `--tasks N` (tasks on each board), `--runs N`, `--warmup N`, `--limit N`, `--depth N`, `--budget-ms N` and `--write-latency`.

## Write latency (the cost of the `0031` indexes)

`--write-latency` measures item writes instead of pages. It gives the maintainers' check of migration `0031`: the six order indexes make each item write update six more index entries.

- **Fixture:** the same fixture, at the same scale arguments.
- **Writes:** `--warmup` writes of each kind without a measurement, then `--runs` writes with one:
  - a create of a task, on each board in turn
  - a move of each new task to the second status
  - a claim of each new task by one of the ten agents
- **Rounds:** three rounds on one fixture. The first round has the `0031` indexes. For the second round, the harness drops them. For the third round, the harness creates them again with the migration's own SQL. The third round shows a drift in time, for example from a larger table.
- **Scope of a measurement:** one `Store` call, through the writer queue. The writer waits up to 2 ms to group commits, so each write takes at least about 2 ms. The index cost adds to that.
- **Index build:** before the rounds, the harness drops the `0040` index (`items_status_priority_owner_rank`) and times the migration's own SQL, which builds it again. The output line is `index build: 0040 … over N items in T ms`. The live install's pre-flight measures the same step on a copy of the live store.

The full-size command:

```bash
cargo bench -p board-store-sqlite --bench query_items -- --write-latency
```

A smoke run:

```bash
cargo bench -p board-store-sqlite --bench query_items -- --tasks 1000 --boards 2 --runs 50 --warmup 5 --write-latency
```

## Shapes

| Shape | Scope | Filter | Order | Page |
|---|---|---|---|---|
| `rank, one board` | one board | none | `rank` | first |
| `<order>, one board` | one board | none | each of `unified`, `updated_desc`, `created_desc`, `priority_desc`, `title`, `status_changed_desc`, `completed_desc`, `due` | first |
| `<order>, all boards` | all boards | none | the same orders | first |
| `<order>, <scope>, page N` | one board for `rank`, else all boards | none | `rank` and the same orders | `--depth` + 1 |
| `owner:@bench-rare, <order>, all boards` | all boards | `owner:@bench-rare` (about 0.1 % of the tasks) | `updated_desc`, `title`, `unified` | first |
| `label:rare, <order>, all boards` | all boards | `label:rare` (a rare label) | `updated_desc`, `title`, `unified` | first |
| `due:overdue, unified, all boards` | all boards | `due:overdue` (before today and not done) | `unified` | first |
| `due:soon, due, all boards` | all boards | `due:soon` (today to 7 days after it) | `due` | first |
| `waiting:@bench-agent-01, waiting_desc, all boards` | all boards | `waiting:@bench-agent-01` (9,990 waits) | `waiting_desc` | first |
| `waiting:@bench-agent-01, waiting_desc, page N` | all boards | the same | `waiting_desc` | `--depth` + 1 |
| `waiting:@bench-rare, waiting_desc, all boards` | all boards | `waiting:@bench-rare` (a few waits on each board) | `waiting_desc` | first (the small set) |
| `waiting:@bench-agent-01,@bench-rare, waiting_desc, …` | all boards | two agents (above the small-set cap) | `waiting_desc` | first and `--depth` + 1 |
| `waiting:@bench-agent-01 priority>=high, waiting_desc, …` | all boards | one agent and a priority | `waiting_desc` | first and `--depth` + 1 |
| `(waiting:@bench-agent-01 OR waiting:@bench-rare OR waiting:@bench-agent-02), waiting_desc, …` | all boards | an OR group of three agents (the widest shape) | `waiting_desc` | first and `--depth` + 1 |
| `group status, one board, rank` | one board | none | `rank` | one group for each status (6), each with its first page |
| `group status_category, all boards, unified` | all boards | none | `unified` | one group for each category (6), each with its first page |
| `group owner, all boards, priority>=high, unified` | all boards | `priority>=high` | `unified` | one group for each owner (11, with `bench-rare`) and the `none` group, each with its first page |
| `facet_counts status, all boards, priority>=high` | all boards | `priority>=high` | (none) | the count for each status (6 for each board), the total and the hidden total |
| `owner:@bench-agent-00 priority>=high, unified` | all boards | `owner:@bench-agent-00 priority>=high` (an owner with about a tenth of the tasks) | `unified` | first: one group's page of the grouped owner shape |
| `facet_counts owner, all boards, priority>=high` | all boards | `priority>=high` | (none) | the count for each owner, the total and the hidden total: the count of the grouped owner shape, three times |

The `size` column of the output shows that a shape is not empty. For a page, it is the number of cards. For a grouped page, it is the number of groups, sub-groups and cards. For the facet counts, it is the number of values. A later-page shape is not in the output when its walk ends before `--depth` pages.

### The concurrent shape

The shapes above run one page at a time, so they never wait for a query permit. The concurrent shape measures the 2-permit limit:

- **A round:** 10 pages at the same time, from separate tasks.
  - The 6 first pages of a unified view that opens: `Store::unified_column` for each category (backlog, queued, active, review, blocked, done) across all boards. This is what `get_unified_column` runs.
  - 4 agent pages across all boards, in keyed orders: `updated_desc`, `created_desc`, `priority_desc` and `title`.
- **Runs:** `--warmup` rounds without a measurement, then `--runs` rounds with one. It uses the same scale arguments, `--limit` and `--budget-ms`.
- **Scope of a measurement:** the time of one page from its start, with its waits for a permit and a connection.
- **Output:** a second table after the shapes above. It has one row for the unified first pages, one row for the agent pages and one row for all pages. Each row gives the count of pages, p50, p95, p99 and the maximum. It also gives the budget stops apart, as counts and as a rate in percent of the pages:
  - `budget`: `query_budget`, the budget stopped the page during its work.
  - `busy`: `query_busy`, the page waited for a permit or a connection until its deadline.

## Results

The official run. It ran under the maintainers' **option A**: on the shared machine at its normal load, with the load recorded. No natural slot with a 5-minute load at or below 8 came before the deadline (2026-11-17 12:00Z), so option B did not apply.

- **Machine:** Apple M3 Ultra, 28 threads, 96 GiB. Other agents' builds and tests ran at the same time.
- **Date and commit:** 2026-11-17, 20:55Z to 21:24Z, main `65da75b7`.
- **Command:** `cargo bench -p board-store-sqlite --bench query_items` (the default scale: 10 boards × 10,000 tasks, 200 runs, 20 warm-up runs, limit 50, depth 20, budget 500 ms), then the same with `--write-latency`. Both ran under the fleet-board heavy lock.
- **Fixture build time:** 812.8 s (pages), 817.0 s (writes).
- **Load (5-minute load average, sampled every 20 s):** 14.11 to 23.11 over the whole run. The fixture build takes most of each run. The last three samples of each run cover the measured part, after the fixture build. In them, the load was 14.18 to 16.16 for the pages and 16.78 to 17.07 for the writes.
- **Judgment (option A):** the maintainers' rule is to compare p95 with the same run's unfiltered shapes. The unfiltered first pages have a p95 from 0.25 ms to 0.41 ms. The later pages have a p95 from 0.30 ms to 1.71 ms. So the load did not make simple pages slow. Each shape has its p95 under 50 ms, with no budget stop. The shape with the least margin is `group owner, all boards, priority>=high, unified`. Its p95 is 49.41 ms, its p99 is 90.41 ms and its maximum is 262.66 ms.

| Shape | Runs | p50 ms | p95 ms | p99 ms | Max ms | Stops |
|---|---|---|---|---|---|---|
| `rank, one board` | 200 | 0.16 | 0.39 | 0.89 | 1.98 | 0 |
| `unified, one board` | 200 | 0.19 | 0.41 | 1.74 | 2.21 | 0 |
| `unified, all boards` | 200 | 0.21 | 0.31 | 0.39 | 0.67 | 0 |
| `updated_desc, one board` | 200 | 0.18 | 0.27 | 0.34 | 0.59 | 0 |
| `updated_desc, all boards` | 200 | 0.16 | 0.31 | 0.42 | 0.50 | 0 |
| `created_desc, one board` | 200 | 0.17 | 0.25 | 0.35 | 0.39 | 0 |
| `created_desc, all boards` | 200 | 0.16 | 0.25 | 0.33 | 0.40 | 0 |
| `priority_desc, one board` | 200 | 0.17 | 0.26 | 0.31 | 0.44 | 0 |
| `priority_desc, all boards` | 200 | 0.19 | 0.41 | 0.58 | 0.73 | 0 |
| `title, one board` | 200 | 0.19 | 0.33 | 0.47 | 0.50 | 0 |
| `title, all boards` | 200 | 0.19 | 0.29 | 0.39 | 0.52 | 0 |
| `status_changed_desc, one board` | 200 | 0.19 | 0.31 | 0.42 | 0.50 | 0 |
| `status_changed_desc, all boards` | 200 | 0.20 | 0.37 | 0.50 | 0.58 | 0 |
| `completed_desc, one board` | 200 | 0.21 | 0.36 | 0.51 | 0.56 | 0 |
| `completed_desc, all boards` | 200 | 0.18 | 0.28 | 0.37 | 0.39 | 0 |
| `rank, one board, page 21` | 200 | 0.18 | 0.33 | 0.42 | 0.47 | 0 |
| `unified, all boards, page 21` | 200 | 0.27 | 0.49 | 0.61 | 0.71 | 0 |
| `updated_desc, all boards, page 21` | 200 | 0.19 | 1.71 | 3.95 | 4.53 | 0 |
| `created_desc, all boards, page 21` | 200 | 0.19 | 0.30 | 0.45 | 0.51 | 0 |
| `priority_desc, all boards, page 21` | 200 | 0.19 | 0.38 | 0.50 | 0.64 | 0 |
| `title, all boards, page 21` | 200 | 0.20 | 0.41 | 0.56 | 0.62 | 0 |
| `status_changed_desc, all boards, page 21` | 200 | 0.19 | 0.40 | 0.49 | 0.65 | 0 |
| `completed_desc, all boards, page 21` | 200 | 0.19 | 0.43 | 0.59 | 0.63 | 0 |
| `owner:@bench-rare, updated_desc, all boards` | 200 | 0.52 | 1.12 | 5.29 | 11.60 | 0 |
| `owner:@bench-rare, title, all boards` | 200 | 0.45 | 0.87 | 1.02 | 1.15 | 0 |
| `owner:@bench-rare, unified, all boards` | 200 | 0.55 | 1.01 | 1.16 | 1.37 | 0 |
| `label:rare, updated_desc, all boards` | 200 | 1.38 | 3.10 | 4.58 | 7.09 | 0 |
| `label:rare, title, all boards` | 200 | 1.80 | 3.47 | 3.85 | 4.20 | 0 |
| `label:rare, unified, all boards` | 200 | 1.38 | 2.44 | 2.78 | 3.24 | 0 |
| `group status, one board, rank` | 200 | 1.47 | 2.53 | 2.97 | 3.53 | 0 |
| `group status_category, all boards, unified` | 200 | 10.95 | 23.87 | 30.69 | 31.73 | 0 |
| `group owner, all boards, priority>=high, unified` | 200 | 26.43 | 49.41 | 90.41 | 262.66 | 0 |
| `facet_counts status, all boards, priority>=high` | 200 | 18.47 | 31.69 | 39.21 | 74.33 | 0 |

### The concurrent shape: results

From the same run.

| Pages | Count | p50 ms | p95 ms | p99 ms | Max ms | Budget stops | Busy stops | Budget % | Busy % |
|---|---|---|---|---|---|---|---|---|---|
| unified first page, all boards | 1200 | 1.26 | 6.74 | 12.56 | 32.12 | 0 | 0 | 0.00 | 0.00 |
| agent keyed page, all boards | 800 | 3.06 | 11.54 | 17.73 | 22.45 | 0 | 0 | 0.00 | 0.00 |
| all pages | 2000 | 1.95 | 9.18 | 15.52 | 32.12 | 0 | 0 | 0.00 | 0.00 |

### Write latency

From the write run, on the same machine and commit. Each round has 200 writes of each kind.

| Write | Round | Runs | p50 ms | p95 ms | p99 ms | Max ms |
|---|---|---|---|---|---|---|
| create | with `0031` | 200 | 5.04 | 15.91 | 32.70 | 37.79 |
| move | with `0031` | 200 | 4.36 | 13.14 | 19.79 | 50.64 |
| claim | with `0031` | 200 | 4.41 | 13.66 | 15.91 | 16.22 |
| create | without `0031` | 200 | 4.48 | 11.60 | 16.58 | 19.56 |
| move | without `0031` | 200 | 3.61 | 8.39 | 11.03 | 20.19 |
| claim | without `0031` | 200 | 3.97 | 13.12 | 14.93 | 17.77 |
| create | with `0031` again | 200 | 4.94 | 13.14 | 17.50 | 23.04 |
| move | with `0031` again | 200 | 4.29 | 13.43 | 18.95 | 21.22 |
| claim | with `0031` again | 200 | 4.11 | 13.67 | 16.27 | 16.44 |

The `0031` indexes add about 0.1 ms to 0.8 ms to the p50 of a write. For a create, the p50 is 4.48 ms without them, and 5.04 ms and 4.94 ms with them. For a move, it is 3.61 ms, 4.36 ms and 4.29 ms. For a claim, it is 3.97 ms, 4.41 ms and 4.11 ms. Under this load, the p95 changes from round to round (create: 11.60 ms without the indexes, 15.91 ms and 13.14 ms with them). So this run does not give a p95 cost.

## The owner seek (before and after)

The official run left the grouped owner shape with the least margin (p95 49.41 ms). #130 measured where its time goes, then added migration `0040` and the owner seek. These runs use a smaller scale. At full scale, one fixture build takes 14 to 22 minutes on this shared machine, so two of them did not fit one heavy job.

- **Machine:** the same Apple M3 Ultra, shared with other agents' work.
- **Command:** `query_items --bench --boards 10 --tasks 3000` (30,000 tasks, 200 runs, 20 warm-up runs). One heavy job ran three runs in turn:
  - the binary of `afeb1246` (schema 39, the old walk)
  - the binary of `30d80cd0` (schema 40, the owner seek)
  - the second binary again, with `--write-latency`
- **Load:** each run started at a 5-minute load at or below 24 and compressed memory at or below 25 %. The script sampled the 5-minute load every 20 s. It was 16.18 to 17.13 (before), 16.63 to 19.54 (after) and 17.84 to 19.69 (writes). This is in the range of the official run (14.1 to 23.1). Compressed memory was 11 % to 19 %.

| Shape | Before p50 | Before p95 | Before p99 | After p50 | After p95 | After p99 |
|---|---|---|---|---|---|---|
| `group owner, all boards, priority>=high, unified` | 11.22 | 13.91 | 17.60 | 7.30 | 8.31 | 11.30 |
| `owner:@bench-agent-00 priority>=high, unified` (one group's page) | 0.96 | 1.68 | 2.18 | 0.31 | 0.37 | 0.41 |
| `facet_counts owner, all boards, priority>=high` | 5.65 | 7.96 | 10.71 | 6.83 | 13.82 | 21.05 |
| `facet_counts status, all boards, priority>=high` | 4.09 | 5.48 | 10.34 | 5.25 | 7.41 | 13.55 |
| `unified, all boards` (not changed by #130) | 0.21 | 0.31 | 0.35 | 0.26 | 0.51 | 9.91 |
| `group status_category, all boards, unified` (not changed by #130) | 7.87 | 23.31 | 43.86 | 3.39 | 8.44 | 11.47 |

All times are in milliseconds. No shape had a budget stop in either run.

- **The grouped owner shape:** p50 35 % lower, p95 40 % lower and p99 36 % lower. One group's page is 3 to 5 times faster. The rest of the grouped page is its count, about a third of `facet_counts owner`.
- **The facet counts:** the after run shows them slower. But the shapes that #130 does not change moved as much between the two runs (for example `group status_category`, p95 23.31 ms then 8.44 ms). So a separate check measured the counts alone:
  - A scratch test made a table of 100,000 rows with the store's key sizes. It counted the table through the `0037` index and the `0040` index in turns, in one process, 50 runs of each.
  - The p50 of a count was 2.38 ms against 2.50 ms (with `priority>=3`), 1.59 ms against 1.68 ms (the whole scope) and 8.15 ms against 8.33 ms (by owner).
  - So the wider index makes a count 2 % to 6 % slower.
- **The index build:** `index build: 0040 items_status_priority_owner_rank over 30000 items in 514.4 ms`. The build time grows with the number of items. The live install's pre-flight measures it on a copy of the live store.
- **Write latency:** the third round of this run (with `0031` again) had a load spike. Its create p50 was 19.34 ms, against 4.39 ms in the first round. So this run gives no write cost. `0040` replaces one index with one index, so a write still updates the same number of indexes for it, with longer entries.
- **Full scale:** the official benchmark runs again at 10 × 10,000 after the merge (the maintainers' condition), with the same load rules.

## The due shapes (after `0039` and `0040`)

This is the official 10 boards × 10,000 tasks run with the due shapes. It ran on main `14f89592` (after #189), on 2026-11-19 from 05:35Z to 05:49Z. The same machine as the official run. The 5-minute load was 13.27 to 17.59 (40 samples, one every 20 s), and compressed memory was 13 % to 14 %. That is in the official run's range, so the run is comparable. No shape had a budget stop.

| Shape | p50 ms | p95 ms | p99 ms | Max ms |
|---|---|---|---|---|
| `due, one board` | 0.18 | 0.23 | 0.25 | 0.26 |
| `due, all boards` | 0.17 | 0.24 | 0.49 | 0.59 |
| `due, all boards, page 21` | 0.16 | 0.20 | 0.24 | 0.26 |
| `due:overdue, unified, all boards` | 0.93 | 1.16 | 1.20 | 1.22 |
| `due:soon, due, all boards` | 0.17 | 0.24 | 0.29 | 0.31 |
| `group owner, all boards, priority>=high, unified` | 15.44 | 16.54 | 20.56 | 29.11 |
| `facet_counts owner, all boards, priority>=high` | 21.48 | 44.02 | 71.92 | 136.07 |
| `facet_counts status, all boards, priority>=high` | 15.71 | 17.87 | 25.66 | 36.15 |

- **The due order** reads two ranges of the `0039` indexes: first the dated cards, then the undated cards. `completed` and `estimate` work the same way. Its first and later pages are as fast as the other keyed orders.
- **`due:overdue`** needs a date before today and a status that is not done. No index serves both, so the unified walk rejects the other rows. Its p95 is 1.16 ms.
- **`facet_counts status`**: p95 17.87 ms and p99 25.66 ms. The re-run after `0040` had p95 35.17 ms and p99 53.21 ms. So the p99 above 50 ms did not come back.
- **`facet_counts owner`** has the least margin in this run: p95 44.02 ms, p99 71.92 ms. Its p50 (21.48 ms) is the same as in the re-run after `0040` (22.71 ms), so the difference is in the tail. The other count shapes moved less between the runs.

## The waiting order (first run, before `0041`)

This first run, before migration `0041` and before the waiting driver, measures the waiting order under option A (normal load, load recorded). It ran on the PR head (based on main `8ebbf634`), on 2026-11-20 from 17:56Z to 18:05Z, at 10 boards × 3,000 tasks, with the default runs, warm-up, limit, depth and budget. The fixture had 10,030 waits: 9,990 for the busy waiter (every third task) and 40 for `bench-rare`. The 5-minute load was 17.81 to 23.32 (26 samples, one every 20 s). No shape had a budget stop.

| Shape | p50 ms | p95 ms | p99 ms | Max ms |
|---|---|---|---|---|
| `updated_desc, all boards` (unfiltered, for comparison) | 0.16 | 0.20 | 0.23 | 0.24 |
| `waiting:@bench-agent-01, waiting_desc, all boards` (9,990 waits) | 31.90 | 35.18 | 37.93 | 44.50 |
| `waiting:@bench-agent-01, waiting_desc, page 21` | 29.82 | 32.22 | 33.55 | 34.45 |
| `waiting:@bench-rare, waiting_desc, all boards` (40 waits, the small set) | 0.18 | 0.24 | 0.27 | 0.40 |

- **A few waits** (the usual case) read through the small set on `items_waiting_on`. A page costs the same as the other selective shapes.
- **10,000 waits for one agent:** p95 35.18 ms in this run. Each page read all of the agent's entries of `items_waiting_on` and sorted them on `waiting_since`, so the cost grew with the number of waits. Migration `0041` adds `items_waiting_since (waiting_on, waiting_since, id)`, so a page for one agent now seeks to its token: see the next section for both runs at 10 × 10,000.

## The waiting order at 10 × 10,000 (before and after `0041`)

Two runs at the official scale, 10 boards × 10,000 tasks, with the default runs, warm-up, limit, depth and budget. The fixture has 10,100 waits: 9,990 for the busy waiter, spread over every priority, and 110 for `bench-rare`. Both runs read through the waiting driver above the small-set cap, so no page reads every task (the plan check `waiting_order_pages_read_the_waiting_index` holds the access path of each shape).

- **Before `0041`** (2026-12-01 03:40Z to 03:59Z; load1 8.81 to 25.22, load5 13.72 to 19.44; fleet-board review launches held): every page read the agents' waits through `items_waiting_on` and sorted them.
- **After `0041`** (2026-12-01 06:18Z to 06:37Z; load1 11.11 to 42.90, load5 9.19 to 30.19; the load rose in the last minutes, where the multi-agent shapes ran): a top-level condition with one agent seeks in `items_waiting_since`; several agents or an OR group still sort.

| Shape | Before: p50 / p95 / p99 ms | After: p50 / p95 / p99 ms |
|---|---|---|
| `waiting:@bench-agent-01` (one agent), first page | 33.47 / 46.13 / 63.19 | 0.45 / 0.88 / 1.64 |
| one agent, page 21 | 32.65 / 36.84 / 52.77 | 0.77 / 9.34 / 15.17 |
| one agent and `priority>=high` | 23.31 / 24.91 / 25.86 | 0.31 / 0.69 / 0.79 |
| one agent and `priority>=high`, page 21 | 21.46 / 25.54 / 44.37 | 0.28 / 0.70 / 0.73 |
| `waiting:@bench-rare` (110 waits, the small set) | 0.44 / 0.57 / 0.64 | 0.59 / 1.19 / 1.50 |
| two agents, first page | 34.92 / 47.08 / 67.72 | 35.27 / 84.97 / 257.39 |
| two agents, page 21 | 33.00 / 54.30 / 91.28 | the budget stopped the walk to the token (no samples) |
| OR group of three agents (the widest shape), first page | 35.25 / 45.36 / 59.91 | 35.07 / 43.97 / 52.43 |
| OR group of three agents, page 21 | 32.81 / 60.78 / 102.44 | 33.66 / 44.51 / 55.83 |

- **One agent** (the "Waiting on you" list): about 1 ms at p99, as the other keyed orders, well under the bar of p95 < 40 ms and p99 < 50 ms.
- **Several agents or an OR group** still read every wait of those agents and sort them, about 35 ms at p50; their tails grow with the load, and in the second run one walk to page 21 reached the 500 ms budget at load1 over 40. The merge below removes that sort.
- `facet_counts owner, all boards, priority>=high` in the second run: p95 17.59 ms, p99 22.54 ms.

## The waiting order of several agents: the merge (after `0041`)

One run at the official scale on the bounded merge of this change (each agent's read merged into the page at once, at most limit + 1 rows kept): 2026-12-02 03:06Z to 03:16Z; load1 4.42 to 12.82, load5 7.54 to 15.04; the fixture took 547.3 s to build. The default runs, warm-up, limit, depth and budget, and the same fixture as above (10,100 waits). Several agents or an OR group read at most limit + 1 matching waits of each agent through `items_waiting_since`, one read per agent from the same token, and merge each read into the page by `(waiting_since, id)`; one agent seeks as before. The "before" column is the second run above (after `0041`, the multi-agent shapes still sorted).

| Shape | Before: p50 / p95 / p99 ms | Merge: p50 / p95 / p99 ms |
|---|---|---|
| two agents, first page | 35.27 / 84.97 / 257.39 | 0.23 / 0.24 / 0.25 |
| two agents, page 21 | the budget stopped the walk (no samples) | 0.23 / 0.25 / 0.26 |
| OR group of three agents, first page | 35.07 / 43.97 / 52.43 | 0.21 / 0.22 / 0.23 |
| OR group of three agents, page 21 | 33.66 / 44.51 / 55.83 | 0.22 / 0.23 / 0.25 |
| one agent, first page | 0.45 / 0.88 / 1.64 | 0.19 / 0.20 / 0.21 |
| one agent, page 21 | 0.77 / 9.34 / 15.17 | 0.19 / 0.20 / 0.22 |
| one agent and `priority>=high`, page 21 | 0.28 / 0.70 / 0.73 | 0.21 / 0.22 / 0.23 |
| `waiting:@bench-rare` (the small set) | 0.59 / 1.19 / 1.50 | 0.32 / 0.34 / 0.36 |

- **Several agents or an OR group**: under 0.3 ms at p99 on the first page and on page 21, well under the bar of p95 < 40 ms and p99 < 50 ms. Each agent's read returns at most limit + 1 matching rows from its token, and the page keeps at most limit + 1 rows plus one read at a time. The index has no board or kind, so a read also visits the agent's waits that the scope or another condition rejects; that work is not bounded by the limit and runs under the page deadline. On this fixture page 21 costs what page 1 costs.
- **One agent** is no worse (the one-agent seek did not change; the load of this run was lower).

## Counts that seek on the priority (before and after)

`facet_counts owner, all boards, priority>=high` had the least margin in the due-shape run. Its p95 was 44.02 ms and its p99 71.92 ms, at 10 × 10,000 and a load of 13 to 18. The target is a p95 under 40 ms and a p99 under 50 ms. #135 lets a count seek on the priority. When every term of the count is on the status or on the priority, the count compiles `items.priority` without the unary `+`, so it reads only the matching priorities of each status. A count with another condition keeps the `+` (#195, R1-D01).

- **Command:** `query_items --bench --boards 10 --tasks 3000` (30,000 tasks, 200 runs, 20 warm-up runs). One heavy job ran the binary of main `6747a8ce` (before), then the binary of `d1fdd0ed` (after). A full-scale pair did not fit one heavy job (a long queue wait and two 12-minute fixture builds).
- **Load:** at the start, the 5-minute load was 18.77 and compressed memory was 10 %. The 5-minute load was 15.31 to 18.58 in the before run and 12.29 to 14.69 in the after run (one sample every 20 s). Every sample was at or below 24.

| Shape | Before p50 / p95 / p99 ms | After p50 / p95 / p99 ms |
|---|---|---|
| `facet_counts owner, all boards, priority>=high` | 6.07 / 9.13 / 11.75 | 4.00 / 5.54 / 6.77 |
| `facet_counts status, all boards, priority>=high` | 4.47 / 5.12 / 10.59 | 2.70 / 3.77 / 9.54 |
| `group owner, all boards, priority>=high, unified` | 6.39 / 6.93 / 7.56 | 5.46 / 6.14 / 6.37 |

- **The facet counts:** `facet_counts owner` is about 35 % to 40 % faster at p50, p95 and p99. `facet_counts status` is 40 % faster at p50. The after run had a lower load, so part of the gain can be the load. A scratch check without load agrees on the direction: the counts by status and the totals with `priority>=high` took half the time or less.
- **The full scale:** this run does not measure the target at 10 × 10,000. #135 stays open until the next official full-scale run meets it.
- **Affinity:** the store binds a priority as an integer (`Priority::level()`). A scratch test on a real store counted 16 cards with `priority>=high` with both `+items.priority` and `items.priority`, the same as a brute-force count. A text bind would differ (0 with the `+`). No path binds text.

## Smoke run (not a measurement)

This is a smoke run at 1,000 tasks × 2 boards (2,000 tasks), after PR C's merge of PRs D and E. It used the default 200 runs and 20 warm-up runs. Other builds used the same machine at that time. The run shows that the harness works and that every shape runs. Its numbers do not predict the full size. `rank, one board, page 21` is not in the output: one board has 1,000 tasks, so the walk ends after 20 pages.

The PR F smoke run of the concurrent shape, with the same command and scale (50 rounds, 5 warm-up rounds), on a shared machine:

```text
concurrent: 6 unified first pages and 4 agent pages at one time, 50 rounds
pages                               count   p50 ms   p95 ms   p99 ms   max ms budget   busy budget %   busy %
unified first page, all boards        300     0.57     1.14     1.49     1.79      0      0     0.00     0.00
agent keyed page, all boards          200     1.15     1.57     1.94     2.18      0      0     0.00     0.00
all pages                             500     0.84     1.45     1.77     2.18      0      0     0.00     0.00
```

```text
fixture: 2 boards x 1000 tasks, built in 10.0 s
machine: macos aarch64, 28 threads; limit 50; 20 warm-up runs; budget 500 ms
shape                                                 runs   p50 ms   p95 ms   p99 ms   max ms stops  size
rank, one board                                        200     0.14     0.21     0.25     0.27     0    50
unified, one board                                     200     0.16     0.26     0.28     0.32     0    50
unified, all boards                                    200     0.15     0.24     0.28     0.30     0    50
updated_desc, one board                                200     0.15     0.22     0.26     0.27     0    50
updated_desc, all boards                               200     0.14     0.20     0.22     0.25     0    50
created_desc, one board                                200     0.15     0.21     0.24     0.27     0    50
created_desc, all boards                               200     0.13     0.21     0.25     0.26     0    50
priority_desc, one board                               200     0.17     0.27     0.32     0.32     0    50
priority_desc, all boards                              200     0.14     0.22     0.26     0.29     0    50
title, one board                                       200     0.15     0.22     0.25     0.27     0    50
title, all boards                                      200     0.14     0.23     0.26     0.27     0    50
status_changed_desc, one board                         200     0.15     0.21     0.26     0.27     0    50
status_changed_desc, all boards                        200     0.13     0.19     0.23     0.25     0    50
completed_desc, one board                              200     0.15     0.22     0.26     0.28     0    50
completed_desc, all boards                             200     0.15     0.43     1.40     5.46     0    50
unified, all boards, page 21                           200     0.17     0.31     1.80     2.42     0    50
updated_desc, all boards, page 21                      200     0.14     0.21     0.24     0.25     0    50
created_desc, all boards, page 21                      200     0.14     0.21     0.25     0.28     0    50
priority_desc, all boards, page 21                     200     0.14     0.22     0.26     0.27     0    50
title, all boards, page 21                             200     0.15     0.24     0.27     0.29     0    50
status_changed_desc, all boards, page 21               200     0.13     0.19     0.24     0.26     0    50
completed_desc, all boards, page 21                    200     0.14     0.20     0.23     0.24     0    50
owner:@bench-rare, updated_desc, all boards            200     1.08     1.42     1.59     1.64     0     4
owner:@bench-rare, title, all boards                   200     1.06     1.38     1.49     1.92     0     4
owner:@bench-rare, unified, all boards                 200     1.34     1.75     1.96     2.07     0     4
group status, one board, rank                          200     0.82     1.70     6.43    10.72     0   306
group status_category, all boards, unified             200     1.12     2.08     2.45     4.30     0   306
group owner, all boards, priority>=high, unified       200    11.54    29.40    45.82    75.30     0   561
facet_counts status, all boards, priority>=high        200     0.34     0.69     0.80     1.11     0    12
```

A second smoke run with `--budget-ms 0` (5 runs, `--depth 2`) stopped every call, also each grouped call and each facet count. Each later-page row shows `walk`.
