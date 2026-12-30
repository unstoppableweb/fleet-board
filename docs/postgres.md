# PostgreSQL workspace: operator runbook

`boardd migrate` makes or upgrades a PostgreSQL workspace schema.
`boardd --store postgres` serves it. The crate needs PostgreSQL 17 and a
UTF8 database.

Keep one PostgreSQL server session for each `boardd` connection. The
workspace advisory lock and cached prepared statements belong to that
session. Do not use a transaction-mode connection pooler between `boardd`
and PostgreSQL. A TCP pass-through proxy such as the Cloud SQL Auth Proxy
keeps one server session per client connection and is suitable.

**PostgreSQL mode is an internal milestone.** A quiet boardd detects the
loss of its workspace lock in about 5 seconds when one check finds no
lock row, and in about 14 seconds at most when two checks fail (an
estimate: see "The workspace lock"). A store that is paired with the
lock also checks `pg_catalog.pg_locks` on its own transaction
connection in each write, right before COMMIT (matching the lock
session's backend PID and start time, current database OID, and advisory
lock key).
Boardd stops without a drain of queued writes. At commit:

- A missing lock row, or a failed check, trips the shared `WriteFence`,
  arms the exit watchdog, and rolls back with no COMMIT sent. The
  write returns the fixed fence text, which no retry runs again.
- A fence trip that the local check after the `pg_locks` check sees
  rolls back with no COMMIT sent.
- A loss after the last check, and before the server ends COMMIT, can
  apply on the server. `settings.postgres_write_lock` orders that
  write before the first write of a successor.
- A COMMIT with a disrupted reply leaves the caller without a
  result.

`boardd migrate` checks the fence flag before its COMMIT, not
`pg_locks` (see "Pre-commit lock check"). Use the PostgreSQL store for
internal testing while remaining store gaps are completed.

## Two roles

Use two login roles. The administrator makes them one time.

- The **owner** role owns the workspace schema. `boardd migrate` uses it. It
  can change the schema.
- The **runtime** role has data privileges only. The daemon uses it. It
  does not change the schema.

Replace `SCHEMA`, `OWNER`, and `RUNTIME` with the names for your workspace.
Use plain lowercase identifiers. This SQL gives the runtime role access
to the schema and to sequences that the owner creates in it.

```sql
CREATE ROLE OWNER   LOGIN NOINHERIT NOCREATEDB NOCREATEROLE;
CREATE ROLE RUNTIME LOGIN NOINHERIT NOCREATEDB NOCREATEROLE;
ALTER ROLE OWNER SET log_parameter_max_length = 0;
ALTER ROLE OWNER SET debug_print_plan = off;
ALTER ROLE OWNER SET tcp_keepalives_idle = 30;
ALTER ROLE OWNER SET tcp_keepalives_interval = 10;
ALTER ROLE OWNER SET tcp_keepalives_count = 3;
ALTER ROLE RUNTIME SET log_parameter_max_length = 0;
ALTER ROLE RUNTIME SET log_parameter_max_length_on_error = 0;
ALTER ROLE RUNTIME SET debug_print_plan = off;
ALTER ROLE RUNTIME SET tcp_keepalives_idle = 30;
ALTER ROLE RUNTIME SET tcp_keepalives_interval = 10;
ALTER ROLE RUNTIME SET tcp_keepalives_count = 3;
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE SCHEMA SCHEMA AUTHORIZATION OWNER;
SET ROLE OWNER;
CREATE TABLE SCHEMA.migration_lock ();
RESET ROLE;
GRANT USAGE ON SCHEMA SCHEMA TO RUNTIME;
ALTER DEFAULT PRIVILEGES FOR ROLE OWNER IN SCHEMA SCHEMA
    GRANT USAGE, SELECT ON SEQUENCES TO RUNTIME;
```

Set `debug_print_plan = off` to disable debug plan output. This output can
include bind values from custom plans. If PostgreSQL loads `auto_explain`,
run these commands as a superuser to disable its plan output for both roles.

```sql
ALTER ROLE OWNER SET auto_explain.log_min_duration = -1;
ALTER ROLE RUNTIME SET auto_explain.log_min_duration = -1;
```

The `auto_explain.log_parameter_max_length = 0` setting disables the
separate parameter list. Custom plans can include bind values with this
setting.

Set each password in `psql` with `\password OWNER` and
`\password RUNTIME`. Never write a password in SQL text: the server can
log the statement, and `psql` keeps it in its history.

### Runtime table grants

After each successful migration, print the table grants with the same
`boardd` binary. This command needs no database connection or credentials.
Use the name of the runtime login role for `RUNTIME`. The command refuses
`public`, which gives access to all roles.

```sh
boardd migrate --database-schema SCHEMA --print-grants RUNTIME > runtime-grants.sql
```

Connect with `psql` as the owner and begin a transaction. If the runtime
role has table-level `UPDATE` on `deliveries` from an older push delivery
setup, revoke it first:

```sql
REVOKE UPDATE ON SCHEMA.deliveries FROM RUNTIME;
```

The script only adds grants. If the runtime role has `DELETE` on `comments`,
revoke it in the same transaction.

```sql
REVOKE DELETE ON SCHEMA.comments FROM RUNTIME;
```

Then run `\i runtime-grants.sql` in the same session, and commit if all
statements succeed. After the commit,
`has_column_privilege('RUNTIME', 'SCHEMA.deliveries', 'state', 'UPDATE')`
must be true and
`has_table_privilege('RUNTIME', 'SCHEMA.deliveries', 'UPDATE')` must be false.
`has_table_privilege('RUNTIME', 'SCHEMA.comments', 'DELETE')` must also be
false.

The grants let the runtime role do these operations.

- Read workspace metadata for the open check.
- Read and change boards, items, milestones, comments, and their links.
- Maintain wiki pages and their revisions. Track mentions and favorites.
- Record attachment moves, blob state and pending erasures. The store
  locks blob-state rows to update generations. It deletes handled erasures
  with their source rows.
- Record events and their board index. Update only the specified columns
  of events, keyed results, and inbox notices for redaction.
- Manage inbox fan-out, delivery channels, and delivery queues. The
  delivery column grants cover queue updates and redaction.
- Delete an unread overflow digest when a new digest replaces it. Delete
  read messages past `inbox.read_retention` and inbox events older than 30
  days. Delete instruction revisions when no board or pending message
  refers to them.

Keep `migration_lock`, `board_slug_locks` and `item_key_locks` private to the
owner. The schema check refuses a workspace with grants to other roles
on these tables.

## Run `boardd migrate`

Stop `boardd` and automatic restarts. Drain and close all workspace pools.
The wait upgrade requires an offline workspace. Apply the logging settings
in [Two roles](#two-roles) to existing roles. Keep clients offline through
the runtime check below.

**Version 11 prerequisite (`pg_trgm`).** Migration `0011` creates a
GIN trigram index on `lower(title)`. The `pg_trgm` extension must be
installed in the database before `boardd migrate` runs. Run
`CREATE EXTENSION IF NOT EXISTS pg_trgm;` per database with a
superuser or, in PostgreSQL 17+ where `pg_trgm` is a _trusted_
extension, a role with `CREATE` on the database. If `pg_trgm` is
installed outside `public`, the migrator role also needs
`USAGE` on the extension schema. The extension lives at database scope,
not per schema, so one installation covers every workspace schema
that shares the database. The migration is safe to retry: schema
changes run inside a transaction, and the version check skips steps
that completed in a prior run.

**Version 12 (`title_fold`).** Migration `0012` adds a `title_fold`
column to `items`, backfills existing rows in Rust, and moves the GIN
trigram index onto it. The column stores the Unicode-lowercased title
written by the Rust runtime, giving title search parity with SQLite on
every server locale (including `LC_CTYPE=C`). No new grant is required;
the runtime role's existing `SELECT`, `INSERT`, and `UPDATE` on `items`
cover it.

**Version 13 (board appearance).** Migration `0013` checks the board JSON
for the reserved `icon` and `color` keys. It preserves all board rows.
The migration needs no additional grant.

**Version 14 (project milestones).** Migration `0014` adds
`project_milestones`, nullable `items.milestone_id` (`ON DELETE RESTRICT`),
three indexes, and the `guard_milestone()` trigger function. The
[runtime table grants](#runtime-table-grants) give access to
`project_milestones`.

**Version 15 (project appearance).** Migration `0015` checks item JSON
for the reserved `icon` and `color` keys and advances the SQLite format
marker to 52. It preserves item rows and needs no additional grant.

**Version 16 (owner assignment).** Migration `0016` adds a nullable
`items.owner_assigned_at` column and advances the SQLite format marker to 53.
It preserves item rows and needs no additional grant. For rollback, see the
[downgrade step](#downgrade-from-version-16-to-version-15).

**Version 17 (personal board order).** Migration `0017` adds
`agent_board_order` and advances the SQLite format marker to 54.
Apply the runtime grants again to let the daemon use the new table.
See the [downgrade step](#downgrade-from-version-17-to-version-16).

The command takes the [workspace lock](#the-workspace-lock). If another
session holds the lock, the command exits 3 and changes nothing. It
creates or upgrades the schema. A run on a current schema changes
nothing. The command starts no daemon and uses no `--home` directory.

```sh
export BOARD_DATABASE_OWNER_URL_FILE=/run/secrets/board-owner-url
boardd migrate --database-schema SCHEMA [--database-sslmode MODE] [--database-ca-file PATH]
```

The command prints these lines on stdout:

```text
schema: SCHEMA
store_id: dbs_...
version: 0 -> 16 (created)       # or "15 -> 16 (upgraded)", or "16 -> 16 (already current)"
```

The `store_id` stays the same on every next run.

When `boardd migrate` succeeds, copy `store_id` from its stdout. Apply the
[runtime table grants](#runtime-table-grants). They give access to
`item_waits` from version 9. For the event board index from version 10, they
give `SELECT` for the open check and `INSERT` for each event.

For an upgrade to version 11, install `pg_trgm` first (see the
prerequisite above). Migration `0011` adds a GIN index only; no
new table is created and no existing grant changes.

For an upgrade to version 12, no additional grant is needed.
Migration `0012` adds `title_fold` to `items`, backfills existing
rows, and then builds the replacement GIN index. The existing runtime
role grant on `items` covers the new column.

Plan an offline upgrade window for version 12 on large workspaces:
adding the column acquires an `ACCESS EXCLUSIVE` lock on `items` for
the duration of the migration transaction, including the batch
backfill and the GIN index build. Version 12 is forward-only with no
down migration: a version 11 binary does not populate `title_fold`
and fails on inserts into `items` against a version 12 schema. Stop
version 11 binaries before running `boardd migrate` and start only
version 12 binaries afterward.

Use the runtime role for the open check. On the `board_store_postgres`
runtime `Endpoint`, call `open_runtime(schema, Some(store_id))` with the
schema and store ID from the command output. Start matching clients only
if the check returns the same store ID.

| Option | Variable | Meaning |
|---|---|---|
| `--database-schema NAME` | `BOARD_DATABASE_SCHEMA` | Required. A plain lowercase identifier. There is no default. |
| `--database-sslmode MODE` | `BOARD_DATABASE_SSLMODE` | `verify-full` (default) checks the certificate chain and the server name. `disable` is plain text. It needs a loopback IP address (`127.0.0.1`, `::1`) or a Unix socket, and prints one warning line. |
| `--database-ca-file PATH` | `BOARD_DATABASE_CA_FILE` | PEM file of the certificates to trust, in place of the system roots. `verify-full` only. |
| `--print-grants ROLE` | None | Prints the runtime table grants to stdout without a database connection. |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done, also when the schema was already current. |
| 1 | A connection, TLS, authentication, lock wait, server version, encoding, parameter logging, or output error. An unknown commit result also returns 1. Run the migration again to check its result. |
| 2 | An invalid option, schema name, runtime role name, URL, CA file, or URL file. |
| 3 | Another session holds the workspace lock. |
| 4 | The workspace refuses migration: the schema is missing, not empty, corrupt, not usable as the current schema, newer than this build, or has an unreadable version. |

If the lock connection fails, `boardd migrate` can print
`PostgreSQL server is unreachable` or `PostgreSQL authentication failed`.
Check the owner URL and the owner role.

After a TLS failure, a second line names the class: the certificate is not
trusted, not valid for the host, or expired.

### Downgrade from version 17 to version 16

Stop the workspace and drain its connections. Keep the schema 16 backup.
Replace `__workspace__` with the validated workspace name. Run the SQL as
the migrator with `psql -X -v ON_ERROR_STOP=1 -f FILE`. This step removes
personal board orders.

```sql
BEGIN;
SET LOCAL search_path TO pg_catalog, pg_temp;
SELECT "__workspace__".acquire_workspace_write_lock();
DO $$
BEGIN
    IF (SELECT value FROM "__workspace__".meta WHERE key = 'postgres_schema') IS DISTINCT FROM '17'
       OR (SELECT value FROM "__workspace__".meta WHERE key = 'sqlite_schema') IS DISTINCT FROM '54' THEN
        RAISE EXCEPTION 'this step needs postgres_schema 17 and sqlite_schema 54';
    END IF;
END $$;
DROP TABLE "__workspace__".agent_board_order;
UPDATE "__workspace__".meta SET value = '16' WHERE key = 'postgres_schema';
UPDATE "__workspace__".meta SET value = '53' WHERE key = 'sqlite_schema';
COMMIT;
```

### Downgrade from version 16 to version 15

Stop the workspace and drain its connections. Keep the pre-upgrade backup
and back up the version 16 workspace. Replace `__workspace__` with the
validated workspace name and run the script as the migrator with
`psql -X -v ON_ERROR_STOP=1 -f FILE`. The step requires
PostgreSQL schema 16 and SQLite format 53. It folds the indexed liveness
clock into both current item JSON projections and drops the assignment
column. This loses the split between assignment and actual activity on
current items, so the older UI can show activity on assignment again. Event
history and saved results retain their original values. Version 15 accepts
absent activity and ignores the optional assignment field on those copies.

```sql
BEGIN;
SET LOCAL search_path TO pg_catalog, pg_temp;
SELECT "__workspace__".acquire_workspace_write_lock();
LOCK TABLE "__workspace__".meta, "__workspace__".items IN SHARE ROW EXCLUSIVE MODE;
DO $$
BEGIN
    IF (SELECT value FROM "__workspace__".meta WHERE key = 'postgres_schema') IS DISTINCT FROM '16'
       OR (SELECT value FROM "__workspace__".meta WHERE key = 'sqlite_schema') IS DISTINCT FROM '53' THEN
        RAISE EXCEPTION 'this step needs postgres_schema 16 and sqlite_schema 53';
    END IF;
END $$;
UPDATE "__workspace__".items SET
    card = ((card::jsonb - 'owner_assigned_at' - 'owner_active_at') ||
            jsonb_strip_nulls(jsonb_build_object('owner_active_at', owner_active_at)))::text,
    data = ((data::jsonb - 'owner_assigned_at' - 'owner_active_at') ||
            jsonb_strip_nulls(jsonb_build_object('owner_active_at', owner_active_at)))::text
WHERE owner_assigned_at IS NOT NULL;
ALTER TABLE "__workspace__".items DROP COLUMN owner_assigned_at;
UPDATE "__workspace__".meta SET value = '15' WHERE key = 'postgres_schema';
UPDATE "__workspace__".meta SET value = '52' WHERE key = 'sqlite_schema';
COMMIT;
```

### Downgrade from version 15 to version 14

Stop the workspace and drain its connections. Keep the pre-upgrade backup.
Replace `__workspace__` with the validated workspace name. Run the SQL as
the migrator with stop-on-error. The step refuses appearance in items, event cards,
saved results, or changes with a `from` or `to` key, even when its value is null.

```sql
BEGIN;
SET LOCAL search_path TO pg_catalog, pg_temp;
SELECT "__workspace__".acquire_workspace_write_lock();
DO $$
BEGIN
    IF (SELECT value FROM "__workspace__".meta WHERE key='postgres_schema') IS DISTINCT FROM '15'
       OR (SELECT value FROM "__workspace__".meta WHERE key='sqlite_schema') IS DISTINCT FROM '52' THEN
        RAISE EXCEPTION 'this step needs postgres_schema 15 and sqlite_schema 52';
    END IF;
    IF EXISTS (SELECT 1 FROM "__workspace__".items WHERE card::jsonb ?| ARRAY['icon','color']
            OR data::jsonb ?| ARRAY['icon','color'])
       OR EXISTS (SELECT 1 FROM "__workspace__".events WHERE kind IN ('item_created','item_updated')
            AND jsonb_path_exists(data::jsonb,
                '$.changes[*] ? ((@.field == "icon" || @.field == "color") && (exists(@.from) || exists(@.to)))'))
       OR EXISTS (
            SELECT 1 FROM (
                SELECT data::jsonb -> 'item' AS card FROM "__workspace__".events
                UNION ALL
                SELECT card FROM "__workspace__".idempotency
                CROSS JOIN LATERAL (SELECT (CASE WHEN starts_with(result, 'hosted:') THEN substr(result, 8)
                                                ELSE result END)::jsonb AS saved) AS ledger
                CROSS JOIN LATERAL (VALUES (saved), (saved->'item'), (saved->'payload'),
                                           (saved#>'{payload,item}')) AS copies(card)
            ) AS cards
            WHERE card->>'kind' = 'project' AND starts_with(card->>'id', 'prj_')
              AND card ?| ARRAY['icon','color']) THEN
        RAISE EXCEPTION 'project appearance data must be absent';
    END IF;
END $$;
UPDATE "__workspace__".meta SET value='14' WHERE key='postgres_schema';
UPDATE "__workspace__".meta SET value='51' WHERE key='sqlite_schema';
COMMIT;
```

### Downgrade from version 14 to version 13

Stop all workspace daemons and migration jobs. Keep a verified version 13
backup. Replace `__workspace__` with the workspace schema in this script.
Run the script as the migrator with `psql -X -v ON_ERROR_STOP=1 -f FILE`.
The script requires PostgreSQL schema 14 and SQLite format 51. It aborts
if any milestone row or any task milestone assignment exists. Start the
version 13 binaries after a successful commit.

```sql
BEGIN;
SET LOCAL search_path TO pg_catalog, pg_temp;
SELECT "__workspace__".acquire_workspace_write_lock();
LOCK TABLE "__workspace__".meta, "__workspace__".items IN SHARE ROW EXCLUSIVE MODE;
DO $$
BEGIN
    IF (SELECT value FROM "__workspace__".meta WHERE key = 'postgres_schema') IS DISTINCT FROM '14'
       OR (SELECT value FROM "__workspace__".meta WHERE key = 'sqlite_schema') IS DISTINCT FROM '51' THEN
        RAISE EXCEPTION 'this step needs postgres_schema 14 and sqlite_schema 51';
    END IF;
    LOCK TABLE "__workspace__".project_milestones IN SHARE ROW EXCLUSIVE MODE;
    IF EXISTS (SELECT 1 FROM "__workspace__".project_milestones)
       OR EXISTS (SELECT 1 FROM "__workspace__".items WHERE milestone_id IS NOT NULL) THEN
        RAISE EXCEPTION 'project milestone data must be absent';
    END IF;
END $$;
DROP TRIGGER items_milestone_guard_insert ON "__workspace__".items;
DROP TRIGGER items_milestone_guard_update ON "__workspace__".items;
DROP TRIGGER project_milestones_project_insert ON "__workspace__".project_milestones;
DROP TRIGGER project_milestones_project_update ON "__workspace__".project_milestones;
DROP FUNCTION "__workspace__".guard_milestone();
DROP INDEX "__workspace__".items_milestone;
DROP INDEX "__workspace__".items_project_milestone_status;
ALTER TABLE "__workspace__".items DROP COLUMN milestone_id;
DROP TABLE "__workspace__".project_milestones;
UPDATE "__workspace__".meta SET value = '13' WHERE key = 'postgres_schema';
UPDATE "__workspace__".meta SET value = '50' WHERE key = 'sqlite_schema';
COMMIT;
```

### Downgrade from version 13 to version 12

Stop all workspace daemons and migration jobs. Keep a verified version 12
backup. Replace `__workspace__` with the workspace schema in this script.
Run the script as the migrator with `psql -X -v ON_ERROR_STOP=1 -f FILE`.
The script requires PostgreSQL schema 13 and SQLite format 50. It aborts
if a stored choice, event, or replay result contains appearance data.
Start the version 12 binaries after a successful commit.

```sql
BEGIN;
SET LOCAL search_path TO pg_catalog, pg_temp;
LOCK TABLE "__workspace__".meta, "__workspace__".boards, "__workspace__".events,
    "__workspace__".idempotency IN SHARE ROW EXCLUSIVE MODE;
DO $$
BEGIN
    IF (SELECT value FROM "__workspace__".meta WHERE key = 'postgres_schema') IS DISTINCT FROM '13'
       OR (SELECT value FROM "__workspace__".meta WHERE key = 'sqlite_schema') IS DISTINCT FROM '50' THEN
        RAISE EXCEPTION 'this step needs postgres_schema 13 and sqlite_schema 50';
    END IF;
    IF EXISTS (
        SELECT 1 FROM "__workspace__".boards WHERE data::jsonb ?| ARRAY['icon', 'color']
    ) OR EXISTS (
        SELECT 1 FROM "__workspace__".events
        WHERE kind IN ('board_created', 'board_updated') AND (
            (data::jsonb -> 'board') ?| ARRAY['icon', 'color']
            OR jsonb_path_exists(data::jsonb, '$.changes[*] ? (@.field == "icon" || @.field == "color")'))
    ) OR EXISTS (
        SELECT 1 FROM "__workspace__".idempotency
        CROSS JOIN LATERAL (
            SELECT (CASE WHEN starts_with(result, 'hosted:') THEN substr(result, 8)
                         ELSE result END)::jsonb AS value
        ) AS replay
        WHERE replay.value #> '{board,icon}' IS NOT NULL
           OR replay.value #> '{board,color}' IS NOT NULL
           OR replay.value #> '{payload,board,icon}' IS NOT NULL
           OR replay.value #> '{payload,board,color}' IS NOT NULL
    ) THEN
        RAISE EXCEPTION 'board appearance data must be absent';
    END IF;
END $$;
UPDATE "__workspace__".meta SET value = '12' WHERE key = 'postgres_schema';
UPDATE "__workspace__".meta SET value = '49' WHERE key = 'sqlite_schema';
COMMIT;
```

## The workspace lock

One boardd serves a schema. A session-level advisory lock on a key made
from the schema name enforces this. The daemon takes the lock before it
opens the store and frees it after it closes the store. After an error
or a panic, the daemon keeps the lock to the end of the process. The
lock is per database, not per role. It never waits: a second daemon
exits 5 immediately. `boardd migrate` takes the lock too and
exits 3. The lock does not replace the offline upgrade.

Change milestones and the kind of an item only through the board, not with
direct SQL.

- **The key:** one 64-bit number for `pg_try_advisory_lock(bigint)`. It
  is the first 8 bytes of SHA-256 over the text `fleet-board workspace
  lock v1`, a zero byte and the schema name, read as a big-endian number
  with the top bit cleared. In `pg_locks` the row has `locktype =
  'advisory'`, `objsubid = 1`, `classid` = the high 32 bits of the key and
  `objid` = the low 32 bits. The key of the schema `workspace` is
  `5190153455420183273`: `classid = 1208426769`, `objid = 2954236649`.
- **Reserved values:** a program that uses the one-number form of the
  advisory lock functions in the same database must not use these
  values. The two-number form is a different key space.
- **A stopped lock holder:** a clean stop and a crash free the lock when the
  server ends the session. After a crash of the host, or a network
  partition, the server ends the session when its server-side keepalive
  probes fail. Exit 5 (exit 3 for `boardd migrate`) after such a stop
  is normal: try again after a minute.
- **A forced exit:** a clean stop drains the store: the writer ran its
  queued writes and every session is closed. If the store does not
  close in 15 seconds, boardd exits with code 1 and keeps the lock to
  the exit. This closes the local connections only. PostgreSQL ends the
  server sessions on its own, and the end of the writer and the release
  of the lock can be at different times. The result of a COMMIT that
  the server did not acknowledge can be unknown to the caller.
- **Read outage:** an unresolved COMMIT can hold the write lock and block
  all reads, including token checks. Readers share a five-second barrier
  attempt and reuse a failure for 250 ms. Set the role keepalives below to
  limit the outage if the server loses contact with the client.
  A stream closes after five seconds of recovery. Resume from its cursor.
- **COMMIT deadline:** the writer closes its session if COMMIT takes more
  than 30 seconds. The result is an unknown write outcome.
- **Server-side keepalives:** the `ALTER ROLE` lines above for both the
  `OWNER` and the `RUNTIME` role make the server probe an idle client
  every 10 seconds after 30 seconds, and end the session after 3 missed
  probes: about a minute. They free the lock after the host of a client
  vanished. `boardd migrate` uses the owner role and the daemon will use
  the runtime role: set both.
- **Client keepalives:** `boardd` sets these on the lock session and on
  the store sessions (10 seconds idle, 5 seconds between probes, 3
  probes), not on the SQL connection of `boardd migrate`. They end the
  client socket of a session when the server or the network path is
  dead. They are a separate setting: they do not free the lock on the
  server, and the writer does not react to them (see "Pre-commit lock
  check").
- **Lock-loss shutdown:** the lock session runs one query every 5
  seconds. It checks that its own session has the lock row in
  `pg_locks`. A missing row, or a closed session, ends the lock in one
  check. The server ends a check that takes more than 3 seconds
  (`statement_timeout`) with an error: one failure, and 2 failures in a
  row end the lock. Every call of the session also has a deadline of 6
  seconds on the client (a late answer counts too): boardd closes the
  socket, and the lock ends in that check. From the loss to the
  detection: 5 seconds when the server ends the session, 11 seconds
  when it stops answering (the tick and the deadline), and about 14
  seconds for two failed checks. That is an estimate. The checks run on
  a fixed clock, and a second check starts 5 seconds after the first
  one started, not after it ended. The parts are: up to 5 seconds to
  the first check, 5 seconds to the start of the second, a server
  timeout of 3 seconds for the second, and up to 1 second of
  scheduling. Then
  boardd logs `daemon.workspace_lock_lost`, fences the
  store, arms the exit watchdog and stops as for SIGTERM, but the
  fenced store runs no queued write. It prints `the workspace lock was
  lost; stopped` and exits with code 1. A supervisor starts it again.
  The watchdog ends the process with `_exit` (no exit handler, no
  flush) 10 seconds after the arm, which is after the detection. It is
  the one `unsafe` call of the workspace. A start that fails after the
  lock is taken arms it too. The monitor of the lock handles the loss
  from the moment the lock exists, also during the start. The lock
  thread trips the fence under the discovery guard, so no discovery
  file or readiness publishes after the loss, and it arms the
  watchdog directly on a dedicated OS thread, with no wait on Tokio.
- **Pre-commit lock check:** the store writer uses a separate session
  paired with `WorkspaceLock`'s shared `WriteFence` (which carries the
  lock session's backend PID, start time, and advisory key). Every write
  path checks `WriteFence` at submission (biased `select!` when waiting for queue
  capacity), before each attempt, across reconnect failures, and before
  `db::commit`. Right before sending COMMIT, `db::commit` queries
  `pg_catalog.pg_locks` on the write connection for the lock session's
  PID and start time, current database OID, and advisory key. A missing row
  (even if a successor boardd took the same key on another PID), a
  query error and an unreadable result each trip `WriteFence`, arm the
  exit watchdog, and roll back the transaction. The write returns the
  fixed fence text, which is not the retry text. After the check,
  `db::commit` checks the fence again, then sends COMMIT. A loss
  after that point can apply on the server, ordered before the first
  write of a successor by `settings.postgres_write_lock`. A COMMIT
  with a disrupted reply leaves the caller without a result. The
  check applies to stores that are paired with a `WorkspaceLock`.
  If the writer trips the fence first, boardd logs
  `daemon.workspace_lock_check_failed` and starts shutdown.
  `boardd migrate` keeps its lock watched, checks the lock before it
  connects and right before its COMMIT, and cancels the running
  statement when the lock ends (exiting with code 1 and printing
  `the workspace lock was lost during the migration`).
  Its check before COMMIT reads the shared fence flag, not `pg_locks`:
  a loss that no check has seen yet, in the last seconds before the
  COMMIT, is not found.
- **One writable server:** the lock session uses the same URL as the
  migrate session and the store. The URL must send all of these sessions
  to the same writable server. Not supported: a DNS name or a proxy that
  spreads sessions over several servers, and a read-only standby. boardd
  refuses a lock on a read-only server. The daemon and `boardd migrate`
  refuse a URL with more than one host (exit 2). It does not check
  that two sessions reach the same server.
- **Pooling:** do not connect through a proxy in transaction pooling
  mode (for example PgBouncer): it breaks session locks. Connect to the
  server, or use session pooling.
- **Role settings:** do not set `idle_session_timeout` or
  `idle_in_transaction_session_timeout` for the runtime role.
- **Connections:** the planned daemon uses 7 sessions of the runtime role: 1
  writer, 5 readers and 1 lock session. `boardd migrate` uses 1 for the
  lock and 1 for the migration. Set `max_connections` and the connection
  cap of the roles for them.

## Start the daemon

This is an internal milestone (see "The workspace lock"). Make the
schema first (`boardd migrate`). Then start boardd as the runtime role:

```sh
export BOARD_DATABASE_URL_FILE=/run/secrets/board-runtime-url
boardd --store postgres --database-schema SCHEMA \
    [--database-sslmode MODE] [--database-ca-file PATH] \
    [--database-store-id dbs_...]
```

`--store` (`BOARD_STORE`) is `sqlite` (the default) or `postgres`. With
`postgres`, the options above and the runtime pair of variables (see
"The database URL") apply. The data root (`--home`) keeps the run
directory, the socket and the logs. boardd opens no `board.db`. It opens
the `attachments` directory of the data root for blob bytes (see the
gaps below). With `--store sqlite`, a runtime URL variable has
no effect: boardd logs one warning line, and a bad `BOARD_DATABASE_*`
value does not stop a start. `boardd migrate` has no `--store` and no
pin. It takes `--database-schema`, `--database-sslmode` and
`--database-ca-file` after `migrate`, and ignores the same options
before it.

Before the CLI starts a daemon, it checks the format of
`BOARD_DATABASE_STORE_ID` if set. This check applies to both stores and
to automatic and foreground starts. The CLI stops with a fixed error
message if the value is not a store ID. It passes neither database URL
nor the corresponding URL file variables to the daemon.

`--database-store-id ID` (`BOARD_DATABASE_STORE_ID`) is the `store_id`
that the schema must have (the `store_id:` line of `boardd migrate`).
Another id is exit 4. Set it: with no pin, a wrong schema name that
names another workspace starts with no error.

Direct inbox messaging, the notices of board, item, comment, member and
wait writes, overflow digest folding, reads, marks, counts, private
streams, hooks, and read-message and 30-day inbox-event retention
pruning, push delivery (outbox, probes, reports, hosted payload
scoping, and fleet repoint) are served on PostgreSQL. The store also
serves private favorites, `delete_item` and `delete_board`. The manifest
includes `wait.target_expired` but omits `backup`. A call to `backup`
returns `unsupported` and writes nothing. Hosted mode is off in `boardd`,
while the store serves hosted scoped reads (`get_board_for_member`, `board_memberships`,
`list_statuses_for_member`, `watch_visibility`). Use `pg_dump` for the
database, and back up `$BOARD_HOME/attachments` from the same recovery
point. The first agent registers as on SQLite, over the socket with no
token, and without delivery channels.

Attachment rows, the per-digest blob state and the erasure ledger are
in PostgreSQL. The store does no blob I/O: `boardd` stores the bytes
in the `attachments` directory of its data root, on local disk.
Object storage is not wired into `boardd`. A `pg_dump` does not
include those bytes. Attachment, comment, item and board deletes record
each digest that loses its last reference. Item and board deletes also
take responsibility for pending erasures of the rows they remove.

Comment threads, edits, revision reads, reactions, comment deletes and
revision purges are served; deleted and purged content is redacted in
place across events, keyed results, inbox notices and deliveries. The
runtime role needs column `UPDATE` grants on `events(data, redacted)`,
`idempotency(result)`, `inbox_events(data)` and
`deliveries(batch_data)` for redaction. Item and board deletes use the
same grants. A board delete also needs `DELETE` on `boards` and
`instruction_revisions`. A nonempty wiki vault prevents board deletion.
Redaction changes live rows. It does not erase old PostgreSQL row
versions, WAL, or backups.

| Exit | Meaning |
|---|---|
| 0 | A clean stop. |
| 1 | A failure: connection, TLS, authentication, server version or encoding, or a lock wait that timed out (start again). |
| 2 | A usage or configuration error: an option, the schema name, the URL, the CA file or the URL file. |
| 3 | Another boardd has the data root (`already running`). |
| 4 | The workspace refuses the start: the schema is missing, not migrated, at another version than this boardd, changed, or has another `store_id` than the pin; the runtime role lacks a privilege; or the server can log bind values. |
| 5 | Another boardd serves the schema (the workspace lock). |

For connection failures, boardd prints fixed text with no connection values.
A second line can identify a TLS problem. Use the text to select the checks.
During connection startup, an incomplete server message can also produce
`PostgreSQL server is unreachable`.

If a host name resolves to several addresses, boardd can try another address
after a login refusal. The attempt succeeds if the server accepts the login,
the session is read-write, and the workspace checks pass. If a workspace
check finds a terminal error, such as a schema or permission error, boardd
reports that error. If the attempt ends without either result, boardd can
report an authentication failure, an unreachable server, or a database
error.

| Refusal text | Operator action |
|---|---|
| `PostgreSQL server is unreachable` | Check that PostgreSQL is running. Check the host and port in the runtime URL. Check network access. If a TLS line appears, check the TLS problem it describes. |
| `PostgreSQL authentication failed` | Check the runtime role name and password. Check that PostgreSQL permits the role to log in from the daemon's address. |
| `could not open the database: connection, authentication or server error; check the runtime URL, the role and the network` | Check the database name and password in the runtime URL. Check that PostgreSQL accepts writes and supports the selected TLS mode. If a TLS line appears, check the problem it describes. Check the PostgreSQL server log. |
| `the server can log bind values` | Use `ALTER ROLE` to set the logging values for the runtime role as shown in [Two roles](#two-roles). Check `debug_print_plan`. If PostgreSQL loads `auto_explain`, check `auto_explain.log_min_duration`. |

To upgrade, stop boardd and run `boardd migrate` as the owner. Apply the
[runtime table grants](#runtime-table-grants) as the owner, then start the
new boardd. Boardd exits with code 4 if the schema is at a different version.
Never migrate down. On Linux, a PostgreSQL start and `boardd migrate` make the
process non-dumpable as their first step: it writes no core dump, and another
process of the same user gets no debugger access to it. `exec` resets this flag.
Boardd sets it again at entry to `main`. It does the same for a start of any
store with `BOARD_DATABASE_URL` or `BOARD_DATABASE_OWNER_URL` set. macOS has no
such switch.
Use the URL file on both systems. On macOS, keep the URL out of the plist
(see [`macos-launchd.md`](macos-launchd.md)).

## The database URL

The URL has a password. `boardd` reads it only from the environment, never
from an argument. An argument is shown by `ps`, shell history and usage errors.

| Role | URL variable | File variable |
|---|---|---|
| Owner (`boardd migrate`) | `BOARD_DATABASE_OWNER_URL` | `BOARD_DATABASE_OWNER_URL_FILE` |
| Runtime (the daemon) | `BOARD_DATABASE_URL` | `BOARD_DATABASE_URL_FILE` |

- Set one of the two variables of a role. Both set, or neither set, is exit 2.
- The URL starts with `postgres://` or `postgresql://`. It is at most 4,096
  bytes. It does not set `sslmode`, `sslnegotiation`, `sslrootcert`, `sslcert`,
  `sslkey`, `channel_binding` or `target_session_attrs`: use the options above.
- **The URL file** must be a regular file with no group or other permission
  bit: mode `0400` or `0600`. A symbolic link is followed, and the file behind
  it is checked. The file holds the URL and at most one line end, up to 4,097
  bytes. Messages name the variable, never the path.
- **Owner:** the user that runs `boardd` must own the file. Another
  owner gets a permission error.
- **Containers:** Docker secrets default to mode `0444` and Kubernetes secret
  volumes to `0644`. Both are refused.
  - Docker Swarm secret: set `uid` to the `boardd` user and `mode: 0400`
    in the secret entry of the service.
  - Compose secret from a file: the secret is a bind mount. The owner
    and mode come from the source file on the host. Set them there.
  - Kubernetes: a secret volume file is owned by root. In an init
    container, create the copy with mode `0400` at creation, in a file
    on an `emptyDir` volume. For example
    `install -m 0400 -o <boardd uid> SRC DEST`. Do not copy the file
    and then run `chmod`.
- **Named pipes:** a named pipe (or a link to one) is refused with no
  wait, as a URL file or a CA file.
- **`ps` and `/proc`:** the same user can read a URL in the environment with
  `ps eww` on macOS or through `/proc/<pid>/environ` on Linux before the
  flag is set. Root can read the environment. Use the `_FILE` variable.
- `boardd` does not pass `BOARD_DATABASE_*` variables to a delivery process.
  An exec channel that names one is refused.
- `boardd` logs no part of the URL. The driver and TLS log targets are
  off at any `--log`, and boardd installs no `log` bridge.
