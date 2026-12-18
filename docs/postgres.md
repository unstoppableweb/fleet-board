# PostgreSQL workspace: operator runbook

`boardd migrate` makes or upgrades a PostgreSQL workspace schema. The daemon
does not start on PostgreSQL yet: only `boardd migrate` uses the
`board-store-postgres` crate. The crate needs PostgreSQL 17 and a UTF8
database.

## Two roles

Use two login roles. The administrator makes them one time.

- The **owner** role owns the workspace schema. `boardd migrate` uses it. It
  can change the schema.
- The **runtime** role has data privileges only. The daemon will use it. It
  does not change the schema.

The administrator SQL below follows the tested fixture
(`crates/board-store-postgres/tests/it/fixture.rs`) and adds the keepalive
lines. Replace `SCHEMA`, `OWNER` and `RUNTIME`. `SCHEMA` is a plain
lowercase identifier.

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
CREATE SCHEMA SCHEMA AUTHORIZATION OWNER;
SET ROLE OWNER;
CREATE TABLE SCHEMA.migration_lock ();
RESET ROLE;
GRANT USAGE ON SCHEMA SCHEMA TO RUNTIME;
ALTER DEFAULT PRIVILEGES FOR ROLE OWNER IN SCHEMA SCHEMA
    GRANT USAGE, SELECT ON SEQUENCES TO RUNTIME;
```

Set each password in `psql` with `\password OWNER` and
`\password RUNTIME`. Never write a password in SQL text: the server can
log the statement, and `psql` keeps it in its history.

Run `boardd migrate` (below). Then connect as the owner and grant the runtime
role its table privileges:

```sql
GRANT SELECT, INSERT, UPDATE, DELETE ON
    SCHEMA.attachments, SCHEMA.blob_erasures, SCHEMA.comments,
    SCHEMA.item_relations, SCHEMA.item_subscribers, SCHEMA.items TO RUNTIME;
GRANT SELECT, INSERT, UPDATE ON
    SCHEMA.blob_states, SCHEMA.item_waits, SCHEMA.mention_events, SCHEMA.mention_sources,
    SCHEMA.wiki_pages, SCHEMA.wiki_vault_usage TO RUNTIME;
GRANT SELECT, INSERT, DELETE ON
    SCHEMA.favorites, SCHEMA.comment_reaction_notices, SCHEMA.comment_reactions,
    SCHEMA.comment_revisions, SCHEMA.comment_thread_participants,
    SCHEMA.item_description_revisions, SCHEMA.item_fields, SCHEMA.item_labels,
    SCHEMA.item_links, SCHEMA.item_pull_requests, SCHEMA.mentions,
    SCHEMA.task_deps, SCHEMA.wiki_revisions TO RUNTIME;
GRANT SELECT, INSERT ON
    SCHEMA.blob_erasure_sources, SCHEMA.item_aliases,
    SCHEMA.item_key_aliases TO RUNTIME;
GRANT SELECT ON SCHEMA.agents, SCHEMA.board_aliases, SCHEMA.board_members,
    SCHEMA.board_watches, SCHEMA.boards, SCHEMA.deliveries,
    SCHEMA.delivery_channels, SCHEMA.events, SCHEMA.hook_cursors,
    SCHEMA.idempotency, SCHEMA.inbox_events, SCHEMA.inbox_overflow_items,
    SCHEMA.inbox_overflow_topics, SCHEMA.instruction_revisions, SCHEMA.labels,
    SCHEMA.messages, SCHEMA.meta, SCHEMA.settings, SCHEMA.statuses TO RUNTIME;
GRANT INSERT ON SCHEMA.events, SCHEMA.inbox_events,
    SCHEMA.instruction_revisions TO RUNTIME;
GRANT INSERT, UPDATE ON SCHEMA.agents, SCHEMA.boards, SCHEMA.settings TO RUNTIME;
GRANT INSERT, DELETE ON SCHEMA.board_aliases, SCHEMA.idempotency TO RUNTIME;
GRANT INSERT, UPDATE, DELETE ON SCHEMA.board_members, SCHEMA.statuses,
    SCHEMA.board_watches, SCHEMA.labels TO RUNTIME;
```

Keep `migration_lock`, `board_slug_locks` and `item_key_locks` private to the
owner. A grant on one of them is refused by the schema check.

## Run `boardd migrate`

Stop `boardd` and automatic restarts. Drain and close all workspace pools.
The wait upgrade requires an offline workspace. Apply the owner logging
settings above to existing roles. If `auto_explain` is loaded, pin
`auto_explain.log_min_duration = -1` for both roles. Keep clients offline
through the runtime check below.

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
version: 0 -> 9 (created)        # or "8 -> 9 (upgraded)", or "9 -> 9 (already current)"
```

The `store_id` stays the same on every next run.

When `boardd migrate` succeeds, copy `store_id` from its stdout. For an
upgrade to version 9, connect as the owner and grant the runtime role
access to the new table:

```sql
GRANT SELECT, INSERT, UPDATE ON SCHEMA.item_waits TO RUNTIME;
```

Use the runtime role for the open check. On the `board_store_postgres`
runtime `Endpoint`, call `open_runtime(schema, Some(store_id))` with the
schema and store ID from the command output. Start matching clients only
if the check returns the same store ID.

| Option | Variable | Meaning |
|---|---|---|
| `--database-schema NAME` | `BOARD_DATABASE_SCHEMA` | Required. A plain lowercase identifier. There is no default. |
| `--database-sslmode MODE` | `BOARD_DATABASE_SSLMODE` | `verify-full` (default) checks the certificate chain and the server name. `disable` is plain text. It needs a loopback IP address (`127.0.0.1`, `::1`) or a Unix socket, and prints one warning line. |
| `--database-ca-file PATH` | `BOARD_DATABASE_CA_FILE` | PEM file of the certificates to trust, in place of the system roots. `verify-full` only. |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Done, also when the schema was already current. |
| 1 | A failure: connection, TLS, authentication, lock wait, server version, encoding or parameter logging, or an unknown commit result (run the command again). |
| 2 | A usage or configuration error: an option, the schema name, the URL, the CA file or the URL file. |
| 3 | Another session holds the workspace lock. |
| 4 | The workspace refuses migration: the schema is missing, not empty, corrupt, not usable as the current schema, newer than this build, or has an unreadable version. |

After a TLS failure, a second line names the class: the certificate is not
trusted, not valid for the host, or expired.

## The workspace lock

`boardd migrate` takes a session-level advisory lock on a key made from
the schema name. The lock is per database, not per role. The daemon does
not take this lock. The lock does not replace the offline upgrade.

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
  probes fail. Exit 3 after such a stop is normal: try again after a
  minute.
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
  server, and the writer does not react to them (see "Not a fence").
- **Not a fence:** the store writer uses a separate session. Loss of the
  lock session frees the lock without stopping the writer. Another
  session can then take the lock while that writer is active.
- **One writable server:** the lock session uses the same URL as the
  migrate session and the store. The URL must send all of these sessions
  to the same writable server. Not supported: a DNS name or a proxy that
  spreads sessions over several servers, and a read-only standby. boardd
  refuses a lock on a read-only server. It does not check that two
  sessions reach the same server.
- **Pooling:** do not connect through a proxy in transaction pooling
  mode (for example PgBouncer): it breaks session locks. Connect to the
  server, or use session pooling.
- **Role settings:** do not set `idle_session_timeout` or
  `idle_in_transaction_session_timeout` for the runtime role.
- **Connections:** the planned daemon uses 7 sessions of the runtime role: 1
  writer, 5 readers and 1 lock session. `boardd migrate` uses 1 for the
  lock and 1 for the migration. Set `max_connections` and the connection
  cap of the roles for them.

## The database URL

The URL has a password. `boardd` reads it only from the environment, never
from an argument. An argument is shown by `ps`, shell history and usage errors.

| Role | URL variable | File variable |
|---|---|---|
| Owner (`boardd migrate`) | `BOARD_DATABASE_OWNER_URL` | `BOARD_DATABASE_OWNER_URL_FILE` |
| Runtime (the daemon, in the next PR) | `BOARD_DATABASE_URL` | `BOARD_DATABASE_URL_FILE` |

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
- **`ps` and `/proc`:** a URL in `BOARD_DATABASE_OWNER_URL` is in the process
  environment. The same user (and root) can read it with `ps eww` on macOS or
  `/proc/<pid>/environ` on Linux. Use the `_FILE` variable.
- `boardd` does not pass `BOARD_DATABASE_*` variables to a delivery process.
  An exec channel that names one is refused.
- `boardd` logs no part of the URL. The driver and TLS log targets pass only at
  `error`, and the platform verifier's log target is off at any `--log`.
