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

The administrator SQL below is the SQL of the tested fixture
(`crates/board-store-postgres/tests/it/fixture.rs`). Replace `SCHEMA`, `OWNER`
and `RUNTIME`. `SCHEMA` is a plain lowercase identifier.

```sql
CREATE ROLE OWNER   LOGIN NOINHERIT NOCREATEDB NOCREATEROLE;
CREATE ROLE RUNTIME LOGIN NOINHERIT NOCREATEDB NOCREATEROLE;
ALTER ROLE OWNER SET log_parameter_max_length = 0;
ALTER ROLE OWNER SET debug_print_plan = off;
ALTER ROLE RUNTIME SET log_parameter_max_length = 0;
ALTER ROLE RUNTIME SET log_parameter_max_length_on_error = 0;
ALTER ROLE RUNTIME SET debug_print_plan = off;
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
`auto_explain.log_min_duration = -1` for both roles. Start matching clients
only on success.

The command takes no daemon lock and starts no daemon. It makes
the schema the first time and upgrades it on a next run. A second run on a current
schema changes nothing. It uses no `--home` directory.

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
| 4 | The workspace refuses migration: the schema is missing, not empty, corrupt, not usable as the current schema, newer than this build, or has an unreadable version. |

After a TLS failure, a second line names the class: the certificate is not
trusted, not valid for the host, or expired.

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
  volumes to `0644`. Both are refused. Docker: set the secret `uid` to
  the `boardd` user and `mode: 0400`. Kubernetes: a secret volume file
  is owned by root: copy it in an init container into a file on an
  `emptyDir` volume, owned by the `boardd` user, with mode `0400`.
- **Named pipes:** a named pipe (or a link to one) is refused with no
  wait, as a URL file or a CA file.
- **`ps` and `/proc`:** a URL in `BOARD_DATABASE_OWNER_URL` is in the process
  environment. The same user (and root) can read it with `ps eww` on macOS or
  `/proc/<pid>/environ` on Linux. Use the `_FILE` variable.
- `boardd` does not pass `BOARD_DATABASE_*` variables to a delivery process.
  An exec channel that names one is refused.
- `boardd` logs no part of the URL. The driver and TLS log targets pass only at
  `error`, and the platform verifier's log target is off at any `--log`.
