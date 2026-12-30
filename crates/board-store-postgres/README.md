# PostgreSQL workspace schema

This crate migrates and validates the PostgreSQL workspace schema for the
store, and stages the first part of the PostgreSQL `Store`. `boardd` uses it
for `boardd migrate` and for `boardd --store postgres` (see
[`docs/postgres.md`](../../docs/postgres.md)). It is for internal use
only. A boardd that loses the workspace lock stops without a drain of
queued writes (`WriteFence`). A store that is paired with a
`WorkspaceLock` also checks `pg_catalog.pg_locks` on the write
connection right before COMMIT. A missing lock row, or a failed
check, trips the fence and rolls back with no COMMIT sent. A loss
after the last check can apply: the runbook lists the cases. It
requires PostgreSQL 17, a UTF8 database, and (from version 11) the
`pg_trgm` extension. Version 10 matches the ported tables of SQLite
schema 49 and adds the hosted blob state. Version 11 adds the GIN
trigram index for title search. Version 12 adds the `title_fold`
column, which stores the Unicode-lowercase title written by the Rust
runtime, and moves the GIN index onto that column so title search
matches SQLite on every server locale. Upgrades preserve the store ID
and existing rows.

| Migration | Schema changes |
| --- | --- |
| `0001_replica_inputs.sql` | Metadata, agents, events, messages, and inbox events |
| `0002_operational_tables.sql` | Settings, idempotency, hooks, inbox overflow, and delivery |
| `0003_boards_and_catalog.sql` | Boards, membership, aliases, statuses, watches, labels, and instruction revisions |
| `0004_board_slug_triggers.sql` | ASCII-folded slug reservations across boards and aliases. A conflict reports `FB001` (`slug_reserved`). |
| `0005_items_comments_attachments_wiki.sql` | Item graph, comments, mentions, attachments, blob state and erasure, wiki, and the metadata write lock |
| `0006_client_session.sql` | Caller session column (`events.client_session`) matching SQLite schema 45 |
| `0007_favorites.sql` | Private favorites and the reverse item index |
| `0008_events_actor.sql` | Activity index on `events(actor, seq)` |
| `0009_item_waits.sql` | Active waits by recipient and item wait history |
| `0010_event_scope_boards.sql` | Boards of each event (`event_scope_boards`), matching SQLite schema 49. The migrator writes the rows of stored events. |
| `0011_items_title_trgm.sql` | GIN trigram index on `lower(title)` for fast substring title search. Requires the `pg_trgm` extension (see `docs/postgres.md`). |
| `0012_items_title_fold.sql` | Adds `title_fold` column (Unicode-lowercase title, written by the Rust runtime; backfilled on upgrade) and moves the GIN trigram index onto it. No new grant is required. |
| `0013_board_appearance.sql` | Checks existing board JSON for the reserved `icon` and `color` keys. Advances the stored format to 50 without changing board rows. See the [downgrade procedure](../../docs/postgres.md#downgrade-from-version-13-to-version-12). |
| `0014_project_milestones.sql` | Project milestones catalog (`project_milestones`), nullable `items.milestone_id` (`ON DELETE RESTRICT`), indexes, and integrity triggers, matching SQLite schema 51. |
| `0015_project_appearance.sql` | Checks item JSON for the reserved `icon` and `color` keys and advances the stored format to 52. See the [downgrade procedure](../../docs/postgres.md#downgrade-from-version-15-to-version-14). |
| `0016_owner_assignment.sql` | Adds the nullable owner assignment clock and advances the stored format to 53. Existing item clocks are preserved. See the [downgrade procedure](../../docs/postgres.md#downgrade-from-version-16-to-version-15). |

After each migration, print the runtime table grants with
`boardd migrate --database-schema SCHEMA --print-grants ROLE`. Apply the
printed SQL as the schema owner. A workspace with `DELETE` on `comments` or
with table-level `UPDATE` on `deliveries` needs the `REVOKE` steps in
[Runtime table grants](../../docs/postgres.md#runtime-table-grants).

Grant `SELECT`, `INSERT`, and `DELETE` on `favorites` to the runtime role.
The store also needs `INSERT` on `inbox_events`. The writer stages each
private event in its transaction and publishes it in commit order.
`delete_item` and `delete_board` record one `favorites_changed` per owner
with current read access. Hosted stores check membership before the
cascade removes the grants and favorites. The same transaction records
unused attachment digests and removes deleted text from events, keyed
results, messages, inbox events, frozen deliveries and linked records.
The writer marks affected read watches before commit.

Direct messaging, the notices of board, item, comment, member and wait
writes, overflow digest folding, inbox reads, marks, counts, private
inbox streams, inbox hooks, and store-level hosted inbox filtering and
item-reference scoping are served on PostgreSQL (with daemon hosted mode
off). Read-message and 30-day inbox-event retention pruning are served.
Push delivery (outbox, channels, probes, health, reports, hosted
payload scoping, and fleet repoint) is served. The runtime role needs
`INSERT`, `UPDATE`, and `DELETE` on `delivery_channels`. It needs
`INSERT`, `DELETE`, and column-level
`UPDATE (state, created_at, next_at, batch_key, batch_data, attempt,
started_at, finished_at, failing_ms, interval_at, waits, lane)` on `deliveries`.
See `docs/postgres.md`.

Wait writes and recipient searches are store operations. The store
serves `find_items` (also by title and for one member), `resolve_items`,
`filter_catalog`, `query_items` (also in a scope and grouped),
`facet_counts`, the unified column and `stats`.
A member-scoped catalog read that names an ungranted board gets
`NotFound`, as for a missing board. A `stats` read takes a query read
share, with no permit of its own. The title filter matches against the
`title_fold` column using a `LIKE` pattern and the GIN trigram index
from migration `0012`. Both the column and the search pattern are
lowercased by the Rust runtime, giving Unicode case-insensitive
matching on every server locale. When a wait target expires, the store
records the event, the asker's private notice and any delivery jobs in
one transaction. The manifest includes `wait.target_expired`.

Comment threads, edits, deletes, revision reads and purges, and
reactions are store operations with their events. An edit sends reply,
mention and subscription inbox notices. A reaction on a comment sends a
reaction notice to the comment's author (one per reactor, comment and
name; a self-reaction sends none). An edit checks agent expiry for its
mentions at the time of the write. Comment deletes and revision purges
redact stored comment text in place across `events`, `idempotency`,
`inbox_events` and `deliveries`, requiring column-level `UPDATE` grants
on `events(data, redacted)`, `idempotency(result)`,
`inbox_events(data)` and `deliveries(batch_data)` in addition to the
table privileges below. A resolve or an edit updates `comments`, an
edit trims `comment_revisions` and derives
`comment_thread_participants` and `mentions` again with `DELETE` and
`INSERT`, and a reaction inserts or deletes in `comment_reactions`.

Wiki page writes, revision reads, and vault quota accounting are store
operations with their events. `create_wiki_page`, `update_wiki_page`,
`append_wiki_page`, `read_wiki_page`, `list_wiki_pages`, and
`list_wiki_revisions` are served. Hosted `read_wiki_page`,
`list_wiki_pages`, and `list_wiki_revisions` check board membership.
Revision trimming and vault quota accounting run inside the write
transaction. `delete_board` refuses a board with a nonempty wiki vault.

The schema owner (the migrating role) is trusted. The verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.

`open_runtime` uses the same verifier in a read-only transaction. It checks
one explicit workspace and returns its stored identity. The runtime role
needs read access to the tables from migrations `0001` through `0004`
(`agents`, `board_aliases`, `board_members`, `board_watches`, `boards`, `deliveries`,
`delivery_channels`, `events`, `hook_cursors`, `idempotency`,
`inbox_events`, `inbox_overflow_items`, `inbox_overflow_topics`,
`instruction_revisions`, `labels`, `messages`, `meta`, `settings` and
`statuses`). Grant those tables and the migration `0005` tables below by
name. Keep `migration_lock`, `board_slug_locks`, and `item_key_locks` private
to the schema owner. A schema-wide table grant would expose those tables
and fail verification. The verifier takes `ACCESS SHARE` locks on runtime
tables before it reads the catalog and metadata, so it sees
changes from any `ACCESS EXCLUSIVE` lock holder it had to wait for. Each lock
wait stops after 5 s with a retryable `LockTimeout`. It reads `meta` only from
the relation that it locked. When the caller gives the expected `store_id`, a
workspace with another `store_id` is refused. Each refusal has its own
`RuntimeOpenError` variant (for example `Older`, `Newer`, `SchemaCorrupt`,
`PermissionDenied` or `StoreIdMismatch`), and no variant holds server text. It
does not run migrations or require access to the private lock tables.

`PgStore` (public with the `store` feature) opens one writer and
five readers as the runtime role. `boardd --store postgres` opens it
for internal testing only; this backend is not production-ready.
Every session needs the read-write primary,
passes `open_runtime` with the same `store_id`, and uses the search path
`pg_catalog, pg_temp`. Grant only the write privileges the store needs,
by name: `INSERT` on `events`; column-level `UPDATE` on
`events(data, redacted)`, `idempotency(result)`, `inbox_events(data)`
and `deliveries(batch_data)` for redaction; `DELETE` on `boards`;
`INSERT` and `UPDATE` on `agents`, `boards`, `settings` (including row
locking on the write-lock row), `messages`, `hook_cursors`,
`inbox_overflow_topics` and `inbox_overflow_items`; `DELETE` on
`messages` (the overflow digest that a new one replaces, and read
messages past the retention horizon), `inbox_overflow_topics` and
`inbox_overflow_items`; `INSERT` and
`DELETE` on `board_aliases`, `idempotency`, `favorites`,
`inbox_events` and `instruction_revisions`; and
`INSERT`, `UPDATE` and `DELETE` on `board_members`, `board_watches`,
`labels` and `statuses`. `mention_events` takes `INSERT` and `UPDATE`
(the notice record of a mention). When upgrading an existing PostgreSQL
workspace to a binary with notice fan-out, re-apply the runtime `GRANT`
statements (adding `INSERT` and `UPDATE` on `inbox_overflow_topics` and
`inbox_overflow_items`, and `DELETE` on `messages`, `inbox_events` and
`instruction_revisions`).

For the runtime role and the migrator role, pin
`log_parameter_max_length = 0` and `debug_print_plan = off`
(and `auto_explain.log_min_duration = -1` when that module is loaded) with
`ALTER ROLE` or `ALTER DATABASE`; a session refuses a configuration-file
value, because a reload can change it. Store errors
hold the SQLSTATE only, server notices are dropped, and the driver's debug
log shows each bind value as `<hidden>`.

Run the `0009` wait upgrade and the `0010` event board backfill offline.
Stop workspace traffic and automatic restarts. Drain and close all reader
and writer pools for the workspace.
Run the migration with the migrator role. The wait backfill checks the
logging settings and sets `log_parameter_max_length_on_error` to zero in
the transaction. On success, start only clients for the new schema version.

Each write transaction reads `meta.postgres_schema` after taking the
write lock and before any data change. If the recorded version does
not match `CURRENT_VERSION`, the write is refused with
`StoreError::SchemaMismatch` and the row state is left unchanged. The
`meta_lock_update_delete` trigger (added in migration `0005`) ensures
that a migration's UPDATE to `meta.postgres_schema` waits for any
writer that holds the write lock before the row changes. After the
migration commits, every write from a session compiled for a different
version is refused; the connection stays alive and each attempt
returns the same error. A session opened with matching code passes
`open_runtime`'s version check and succeeds.
This fence is prospective: only binaries containing `db::check_meta`
(first release `boardd` 0.1.0; pre-change unreleased 0.1.0 builds
skip `db::check_meta` and are not fenced) run the check on each write.
Stop and drain all pre-change sessions before running a migration.
Every migration must lock `settings.postgres_write_lock` (via
`acquire_workspace_write_lock()` or `FOR UPDATE`) before its first
backfill read.

`boardd migrate` takes the per-schema advisory lock and exits 3 if
another session has taken it.

Migration `0005` runtime privileges are listed below. Revision tables
permit inserts and deletion for retention. The erasure ledger permits a
generation update after the worker rechecks the state and references.
Each digest has one `blob_states` row. A write locks it (`FOR UPDATE`,
which needs `UPDATE`) before it adds a reference to the key or records
its erasure, and the runtime role never deletes it. The generation of
the row moves on when a key with no live attachment is published again.
A record in `blob_erasures` has the generation that was current when
the key got no live reference. The daemon reads it with
`checked_blob_erasures_with_generation` and names it in an `ErasedAt`
acknowledgement. That deletes the record only when the named
generation is the generation of the record and of the state row, and no
attachment uses the key. A key-only `Erased` acknowledgement checks the
record against the state row. An `InUse` acknowledgement deletes the
record only while an attachment uses the key. The generation is a
counter that the store keeps. It is not an object generation.
`blob_erasure_sources` takes inserts only, because its rows go with
their record by cascade. `attachments` needs `UPDATE` for the board
change of an item move and `DELETE` for an attachment delete.
The runtime role has `SELECT` access on `meta`. Migration, administrative
metadata edits, and wiki path writes use a shared settings lock. The
migration takes it before the table DDL.

Wiki path lookups use the board ID and `left(path, 256)` as index keys.
Check the full path for equality and order results by the full path. The
path trigger reports SQLSTATE `23505` for a duplicate. Both wiki Markdown
columns accept validated UTF-8 bytes as `bytea`.

| Privileges | Tables |
| --- | --- |
| `SELECT, INSERT, UPDATE, DELETE` | `attachments`, `blob_erasures`, `item_relations`, `item_subscribers`, `items`, `project_milestones` |
| `SELECT, INSERT, UPDATE` | `blob_states`, `comments`, `item_waits`, `mention_events`, `mention_sources`, `wiki_pages`, `wiki_vault_usage` |
| `SELECT, INSERT, DELETE` | `comment_reaction_notices`, `comment_reactions`, `comment_revisions`, `comment_thread_participants`, `item_description_revisions`, `item_fields`, `item_labels`, `item_links`, `item_pull_requests`, `mentions`, `task_deps`, `wiki_revisions` |
| `SELECT, INSERT` | `blob_erasure_sources`, `event_scope_boards`, `item_aliases`, `item_key_aliases` |
