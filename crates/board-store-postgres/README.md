# PostgreSQL workspace schema

This crate migrates and validates the PostgreSQL workspace schema for the
store, and stages the first part of the PostgreSQL `Store`. It is not wired
into `boardd` and is not ready for production use until the store wiring
follow-up lands. It requires
PostgreSQL 17 and a UTF8 database. Version 4 has 19 tables and four board slug
triggers that match SQLite schema 43. An upgrade from version 1, 2, or 3 checks
the existing schema and preserves its store ID and rows. An upgrade refuses a
slug that is both a board's current slug and another board's alias. The upgrade
seeds a private lock table with existing slugs. The table serializes concurrent
writes to the same ASCII-folded slug. The slug triggers report a cross-board
conflict with SQLSTATE `FB001` (`slug_reserved`).

The schema owner (the migrating role) is trusted. The verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.

`open_runtime` uses the same verifier in a read-only transaction. It checks
one explicit workspace and returns its stored identity. The runtime role
needs read access to the 19 ported tables: `agents`, `board_aliases`,
`board_members`, `board_watches`, `boards`, `deliveries`,
`delivery_channels`, `events`, `hook_cursors`, `idempotency`,
`inbox_events`, `inbox_overflow_items`, `inbox_overflow_topics`,
`instruction_revisions`, `labels`, `messages`, `meta`, `settings` and
`statuses`. Grant them by name. Never grant any privilege on
`migration_lock` or `board_slug_locks` to the runtime role, another role or
`PUBLIC`, so do not use `GRANT ... ON ALL TABLES IN SCHEMA`. The verifier
refuses a workspace with such a grant. The verifier takes `ACCESS SHARE`
locks on those tables before it reads the catalog and metadata, so it sees
changes from any `ACCESS EXCLUSIVE` lock holder it had to wait for. Each lock
wait stops after 5 s with a retryable `LockTimeout`. It reads `meta` only from
the relation that it locked. When the caller gives the expected `store_id`, a
workspace with another `store_id` is refused. Each refusal has its own
`RuntimeOpenError` variant (for example `Older`, `Newer`, `SchemaCorrupt`,
`PermissionDenied` or `StoreIdMismatch`), and no variant holds server text. It
does not run migrations or require access to either private lock table.

`PgStore` (crate private; built only with `pg-tests`) opens one writer and
five readers as the runtime role. `boardd` does not construct it, and this
staged backend is not ready for production use until its wiring follow-up
lands. Every session needs the read-write primary,
passes `open_runtime` with the same `store_id`, and uses the search path
`pg_catalog, pg_temp`. Grant only the table write privileges the store needs,
by name: `INSERT` only (append-only) on `events` and `instruction_revisions`;
`INSERT` and `UPDATE` on `agents`, `boards` and `settings` (including row
locking on the write-lock row); `INSERT` and `DELETE` on `board_aliases` and
`idempotency`; and `INSERT`, `UPDATE` and `DELETE` on `board_members` and
`statuses`. Pin `log_parameter_max_length = 0` and `debug_print_plan = off`
(and `auto_explain.log_min_duration = -1` when that module is loaded) with
`ALTER ROLE` or `ALTER DATABASE`; a session refuses a configuration-file
value, because a reload can change it. Store errors
hold the SQLSTATE only, server notices are dropped, and the driver's debug
log shows each bind value as `<hidden>`.
