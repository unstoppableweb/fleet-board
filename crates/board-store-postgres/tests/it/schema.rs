//! Checks for PostgreSQL migrations: clean install, upgrade, refusal of a
//! newer version, workspace isolation, and live parity with SQLite.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use board_core::{
    AgentId, Cursor, EventTag, InboxEvent, InboxEventBody, ItemId, MessageId, Seq, StoreId,
    Timestamp, WikiPath,
};
use board_store_postgres::{
    CURRENT_VERSION, MigrateError, PgStore, RuntimeOpenError, conformance_store, migrate,
    open_runtime,
};
use board_store_sqlite::SCHEMA_VERSION;
use postgres::{Client, Config, GenericClient, IsolationLevel, NoTls, error::SqlState};

use crate::{
    fixture::{Workspace, sqlstate},
    harness::{TestResult, connect, safe, server_config},
};

/// The SQLite tables this workspace ports, plus the hosted blob state.
const PORTED: [&str; 50] = [
    "agent_board_order",
    "agents",
    "attachments",
    "blob_erasure_sources",
    "blob_erasures",
    "blob_states",
    "board_aliases",
    "board_members",
    "board_watches",
    "boards",
    "comment_reaction_notices",
    "comment_reactions",
    "comment_revisions",
    "comment_thread_participants",
    "comments",
    "deliveries",
    "delivery_channels",
    "event_scope_boards",
    "events",
    "favorites",
    "hook_cursors",
    "idempotency",
    "inbox_events",
    "inbox_overflow_items",
    "inbox_overflow_topics",
    "instruction_revisions",
    "item_aliases",
    "item_description_revisions",
    "item_fields",
    "item_key_aliases",
    "item_labels",
    "item_links",
    "item_pull_requests",
    "item_relations",
    "item_subscribers",
    "item_waits",
    "items",
    "labels",
    "mention_events",
    "mention_sources",
    "mentions",
    "messages",
    "meta",
    "project_milestones",
    "settings",
    "statuses",
    "task_deps",
    "wiki_pages",
    "wiki_revisions",
    "wiki_vault_usage",
];

const META_WRITE_TRIGGER: &str = "create trigger meta_lock_update_delete before delete or update";

const INSUFFICIENT_PRIVILEGE: &str = "SQLSTATE 42501";
const UNDEFINED_TABLE: &str = "SQLSTATE 42P01";
const UNIQUE_VIOLATION: &str = "SQLSTATE 23505";
const SLUG_RESERVED: &str = "SQLSTATE FB001";
const SERIALIZATION_FAILURE: &str = "SQLSTATE 40001";

struct TemporaryDatabase {
    admin: Client,
    name: String,
}

impl TemporaryDatabase {
    fn remove(&mut self) -> Result<(), String> {
        self.admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {}", self.name))
            .map_err(safe("drop the test database"))
    }
}

impl Drop for TemporaryDatabase {
    fn drop(&mut self) {
        let _ = self.remove();
    }
}

/// A new workspace at the current version.
fn migrated() -> Result<Workspace, Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    workspace.grant_store_access()?;
    Ok(workspace)
}

fn version_one_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    let mut setup = migrator
        .transaction()
        .map_err(safe("start version 1 setup"))?;
    setup
        .batch_execute(&format!(
            "SET LOCAL search_path TO {}, pg_catalog, pg_temp",
            workspace.schema
        ))
        .map_err(safe("set the version 1 search path"))?;
    setup
        .batch_execute(include_str!("../../migrations/0001_replica_inputs.sql"))
        .map_err(safe("apply migration 0001"))?;
    setup
        .execute(
            "INSERT INTO meta (key, value) VALUES ('postgres_schema', '1'), ('store_id', $1)",
            &[&StoreId::new().to_string()],
        )
        .map_err(safe("write version 1 metadata"))?;
    setup.commit().map_err(safe("commit version 1 setup"))?;
    Ok(workspace)
}

fn version_two_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = version_one_workspace()?;
    let mut migrator = workspace.migrator()?;
    let mut setup = migrator
        .transaction()
        .map_err(safe("start version 2 setup"))?;
    setup
        .batch_execute(&format!(
            "SET LOCAL search_path TO {}, pg_catalog, pg_temp",
            workspace.schema
        ))
        .map_err(safe("set the version 2 search path"))?;
    setup
        .batch_execute(include_str!("../../migrations/0002_operational_tables.sql"))
        .map_err(safe("apply migration 0002"))?;
    setup
        .batch_execute("UPDATE meta SET value = '2' WHERE key = 'postgres_schema'")
        .map_err(safe("write version 2 metadata"))?;
    setup.commit().map_err(safe("commit version 2 setup"))?;
    Ok(workspace)
}

/// The `meta` rows of `schema`.
fn meta(client: &mut Client, schema: &str) -> Result<BTreeMap<String, String>, String> {
    let rows = client
        .query(&format!("SELECT key, value FROM {schema}.meta"), &[])
        .map_err(safe("read meta"))?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// The table names of `schema`, sorted, excluding internal lock tables.
fn tables(client: &mut Client, schema: &str) -> Result<Vec<String>, String> {
    let rows = client
        .query(
            "SELECT tablename::text FROM pg_tables \
             WHERE schemaname = $1 \
               AND tablename NOT IN ('migration_lock', 'board_slug_locks', 'item_key_locks') ORDER BY 1",
            &[&schema],
        )
        .map_err(safe("list tables"))?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// The statement that adds one agent row with the required columns.
fn insert_agent(schema: &str, id: &str, name: &str, token: u8) -> String {
    format!(
        "INSERT INTO {schema}.agents (id, name, token_sha256, kind, state, created_at, data) \
         VALUES ('{id}', '{name}', decode(repeat('{token:02x}', 32), 'hex'), 'agent', 'active', 1, '{{}}')"
    )
}

#[test]
fn board_slug_triggers_reject_cross_board_conflicts_as_runtime() -> TestResult {
    let workspace = migrated()?;
    allow_alias_update(&workspace)?;
    let schema = &workspace.schema;
    let mut runtime = workspace.runtime()?;
    seed_slug_owner(&mut runtime, schema)?;
    insert_board(&mut runtime, schema, "board_b", "Other").map_err(safe("insert another board"))?;
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases VALUES ('Past', 'board_b'); \
             CREATE TEMP TABLE boards (id text, slug text); \
             CREATE TEMP TABLE board_aliases (slug text, board_id text); \
             SET search_path TO pg_temp, pg_catalog"
        ))
        .map_err(safe("set up the second alias and a shadow search path"))?;
    for (statement, failure) in [
        (
            format!("UPDATE {schema}.boards SET slug = 'oLD' WHERE id = 'board_b'"),
            "board update did not reject an alias owned by another board",
        ),
        (
            format!("INSERT INTO {schema}.board_aliases VALUES ('cURRENT', 'board_b')"),
            "alias insert did not reject a slug owned by another board",
        ),
        (
            format!("UPDATE {schema}.board_aliases SET slug = 'cURRENT' WHERE slug = 'Past'"),
            "alias update did not reject a slug owned by another board",
        ),
    ] {
        assert!(
            sqlstate(runtime.batch_execute(&statement)).as_deref() == Some(SLUG_RESERVED),
            "{failure}"
        );
    }
    assert!(
        sqlstate(insert_board(&mut runtime, schema, "board_c", "oLD")).as_deref()
            == Some(SLUG_RESERVED),
        "board insert did not reject an alias owned by another board"
    );
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases VALUES ('CURRENT', 'board_a'); \
             UPDATE {schema}.boards SET slug = 'OLD' WHERE id = 'board_a'"
        ))
        .map_err(safe("allow same-board slugs"))?;
    Ok(())
}

#[test]
fn board_slug_triggers_reject_alias_owner_changes_as_runtime() -> TestResult {
    let workspace = migrated()?;
    allow_alias_update(&workspace)?;
    let schema = &workspace.schema;
    let mut runtime = workspace.runtime()?;
    seed_slug_owner(&mut runtime, schema)?;
    insert_board(&mut runtime, schema, "board_b", "Other").map_err(safe("insert another board"))?;
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases VALUES ('CURRENT', 'board_a')"
        ))
        .map_err(safe("insert a same-board alias"))?;
    let update = runtime.batch_execute(&format!(
        "UPDATE {schema}.board_aliases SET board_id = 'board_b' WHERE slug = 'CURRENT'"
    ));
    assert!(
        sqlstate(update).as_deref() == Some(SLUG_RESERVED),
        "alias owner update did not reject a slug owned by another board"
    );
    let owner: String = runtime
        .query_one(
            &format!("SELECT board_id FROM {schema}.board_aliases WHERE slug = 'CURRENT'"),
            &[],
        )
        .map_err(safe("query the alias after the rejected update"))?
        .try_get(0)
        .map_err(safe("read the alias owner"))?;
    assert!(
        owner == "board_a",
        "the rejected update changed the alias owner"
    );
    Ok(())
}

fn allow_alias_update(workspace: &Workspace) -> Result<(), String> {
    let schema = &workspace.schema;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "GRANT UPDATE ON {schema}.board_aliases TO {schema}_rt"
        ))
        .map_err(safe("grant alias updates for the trigger test"))
}

#[test]
fn migration_uses_a_separate_connection_from_the_callers_transaction() -> TestResult {
    let workspace = Workspace::new()?;
    let config = workspace.migrator_config();
    let mut caller = workspace.migrator()?;
    caller
        .batch_execute("CREATE TEMP TABLE caller_rows (value integer)")
        .map_err(safe("create the caller scratch table"))?;
    caller
        .batch_execute("BEGIN; INSERT INTO caller_rows VALUES (1)")
        .map_err(safe("open the caller transaction"))?;
    migrate(&config, NoTls, &workspace.schema)?;
    caller
        .batch_execute("INSERT INTO caller_rows VALUES (2); ROLLBACK")
        .map_err(safe("use and roll back the caller transaction"))?;
    let has_rows: bool = caller
        .query_one("SELECT EXISTS (SELECT 1 FROM caller_rows)", &[])
        .map_err(safe("check the caller rows"))?
        .try_get(0)
        .map_err(safe("read the caller row check"))?;
    assert!(
        !has_rows,
        "migration committed or interrupted the caller transaction"
    );
    Ok(())
}

fn insert_board(
    client: &mut impl GenericClient,
    schema: &str,
    id: &str,
    slug: &str,
) -> Result<u64, postgres::Error> {
    client.execute(
        &format!(
            "INSERT INTO {schema}.boards \
             (id, slug, name, description, instructions, instructions_version, version, \
              created_by, created_at, updated_at, data) \
             VALUES ($1, $2, 'Board', '', '', 1, 1, 'agent_a', 1, 1, '{{}}')"
        ),
        &[&id, &slug],
    )
}

fn seed_slug_owner(client: &mut Client, schema: &str) -> Result<(), String> {
    client
        .batch_execute(&insert_agent(schema, "agent_a", "Alice", 1))
        .map_err(safe("insert the slug owner agent"))?;
    insert_board(client, schema, "board_a", "Current").map_err(safe("insert the slug owner"))?;
    client
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases (slug, board_id) VALUES ('Old', 'board_a')"
        ))
        .map_err(safe("insert the slug owner alias"))
}

#[test]
fn board_slug_triggers_serialize_concurrent_runtime_writes() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut holder = workspace.runtime()?;
    seed_slug_owner(&mut holder, schema)?;
    let other = migrated()?;
    let mut independent = other.runtime()?;
    seed_slug_owner(&mut independent, &other.schema)?;
    independent
        .batch_execute("SET statement_timeout = '3s'")
        .map_err(safe("set the independent workspace wait limit"))?;
    let mut observer = workspace.admin()?;
    let holder_pid: i32 = holder
        .query_one("SELECT pg_backend_pid()", &[])
        .map_err(safe("identify the slug holder"))?
        .try_get(0)
        .map_err(safe("read the slug holder session id"))?;

    for (slug, alias, isolation, expected) in [
        (
            "Shared",
            "shared",
            IsolationLevel::ReadCommitted,
            SLUG_RESERVED,
        ),
        (
            "Repeat",
            "repeat",
            IsolationLevel::RepeatableRead,
            SERIALIZATION_FAILURE,
        ),
    ] {
        let mut waiter = workspace.runtime()?;
        let waiter_pid: i32 = waiter
            .query_one("SELECT pg_backend_pid()", &[])
            .map_err(safe("identify the slug waiter"))?
            .try_get(0)
            .map_err(safe("read the slug waiter session id"))?;
        let mut guard = holder
            .transaction()
            .map_err(safe("start the slug holder"))?;
        insert_board(&mut guard, schema, slug, slug).map_err(safe("hold the board slug"))?;
        insert_board(&mut independent, &other.schema, slug, slug)
            .map_err(safe("insert the same slug in another workspace"))?;

        thread::scope(|scope| -> TestResult {
            let pending = scope.spawn(move || -> Result<Option<String>, String> {
                let mut transaction = waiter
                    .build_transaction()
                    .isolation_level(isolation)
                    .start()
                    .map_err(safe("start the slug waiter"))?;
                transaction
                    .batch_execute("SET LOCAL statement_timeout = '10s'")
                    .map_err(safe("set the slug wait limit"))?;
                let result = transaction.execute(
                    &format!("INSERT INTO {schema}.board_aliases VALUES ($1, 'board_a')"),
                    &[&alias],
                );
                if result.is_ok() {
                    transaction
                        .commit()
                        .map_err(safe("commit the concurrent alias"))?;
                }
                Ok(sqlstate(result))
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            let waited = loop {
                let waiting: bool = observer
                    .query_one(
                        "SELECT $1 = ANY(pg_blocking_pids($2))",
                        &[&holder_pid, &waiter_pid],
                    )
                    .map_err(safe("check the slug wait"))?
                    .try_get(0)
                    .map_err(safe("read the slug wait"))?;
                if waiting || pending.is_finished() || Instant::now() >= deadline {
                    break waiting;
                }
                thread::sleep(Duration::from_millis(10));
            };
            guard.commit().map_err(safe("commit the board slug"))?;
            let result = pending
                .join()
                .map_err(|_| "the slug waiter thread stopped")??;
            assert!(waited, "the alias insert did not wait for the board insert");
            assert!(
                result.as_deref() == Some(expected),
                "the concurrent alias insert returned the wrong SQLSTATE"
            );
            Ok(())
        })?;
    }
    Ok(())
}

fn backend_pid(client: &mut Client) -> Result<i32, String> {
    client
        .query_one("SELECT pg_backend_pid()", &[])
        .map_err(safe("identify a lock connection"))?
        .try_get(0)
        .map_err(safe("read the lock connection id"))
}

fn waits_on_connection(
    observer: &mut Client,
    holder_pid: i32,
    waiter_pid: i32,
    finished: impl Fn() -> bool,
) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let blocked: bool = observer
            .query_one(
                "SELECT $1 = ANY(pg_blocking_pids($2))",
                &[&holder_pid, &waiter_pid],
            )
            .map_err(safe("check the row lock wait"))?
            .try_get(0)
            .map_err(safe("read the row lock wait"))?;
        if blocked || finished() || Instant::now() >= deadline {
            return Ok(blocked);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn metadata_changes_and_runtime_writes_share_the_settings_lock() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    let mut observer = workspace.admin()?;
    // Confirm the seeded row exists and a metadata edit restores it if removed.
    let has_lock = |client: &mut Client| -> Result<bool, String> {
        client
            .query_one(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM {schema}.settings
                     WHERE key = 'postgres_write_lock' AND value = '')"
                ),
                &[],
            )
            .map_err(safe("find the seeded runtime write lock"))?
            .try_get(0)
            .map_err(safe("read the seeded runtime write lock check"))
    };
    assert!(has_lock(&mut migrator)?);
    let lock =
        format!("SELECT 1 FROM {schema}.settings WHERE key = 'postgres_write_lock' FOR UPDATE");
    let reset = format!("UPDATE {schema}.meta SET value = value WHERE key = 'store_id'");
    let delete = format!("DELETE FROM {schema}.meta WHERE key = 'store_id'");
    assert_eq!(
        sqlstate(runtime.batch_execute(&reset)).as_deref(),
        Some(INSUFFICIENT_PRIVILEGE)
    );

    for (held, waiting) in [(&lock, &reset), (&reset, &lock), (&delete, &lock)] {
        let (holder, waiter) = if held == &lock {
            (&mut runtime, &mut migrator)
        } else {
            (&mut migrator, &mut runtime)
        };
        let (holder_pid, waiter_pid) = (backend_pid(holder)?, backend_pid(waiter)?);
        let mut guard = holder
            .transaction()
            .map_err(safe("start the metadata lock holder"))?;
        guard
            .batch_execute(held)
            .map_err(safe("hold the metadata write lock"))?;
        thread::scope(|scope| -> TestResult {
            let pending = scope.spawn(move || {
                waiter
                    .batch_execute("SET statement_timeout = '8s'")
                    .map_err(safe("limit the metadata lock wait"))?;
                waiter
                    .batch_execute(waiting)
                    .map_err(safe("complete the waiting statement"))
            });
            let blocked = waits_on_connection(&mut observer, holder_pid, waiter_pid, || {
                pending.is_finished()
            })?;
            if held == &delete {
                guard
                    .rollback()
                    .map_err(safe("roll back the metadata delete"))?;
            } else {
                guard
                    .commit()
                    .map_err(safe("commit the metadata lock holder"))?;
            }
            pending
                .join()
                .map_err(|_| "the metadata lock waiter stopped")??;
            assert!(
                blocked,
                "a metadata change and a runtime write did not wait on the same row"
            );
            Ok(())
        })?;
    }
    migrator
        .batch_execute(&format!(
            "DELETE FROM {schema}.settings WHERE key = 'postgres_write_lock'; {reset}"
        ))
        .map_err(safe("edit metadata after deleting the runtime write lock"))?;
    assert!(
        has_lock(&mut migrator)?,
        "metadata edit did not restore the lock row"
    );
    Ok(())
}

#[test]
fn metadata_edits_acquire_the_settings_lock_after_concurrent_removal() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut holder = workspace.migrator()?;
    let mut observer = workspace.admin()?;
    let mut restored = Vec::new();
    for statement in [
        format!("UPDATE {schema}.meta SET value = value WHERE key = 'store_id'"),
        format!("DELETE FROM {schema}.meta WHERE key = 'lock_probe'"),
    ] {
        let mut editor = workspace.migrator()?;
        editor
            .batch_execute(&format!(
                "SET statement_timeout = '8s';
                 INSERT INTO {schema}.meta VALUES ('lock_probe', '') ON CONFLICT DO NOTHING;
                 INSERT INTO {schema}.settings VALUES ('postgres_write_lock', '')
                 ON CONFLICT DO NOTHING"
            ))
            .map_err(safe("prepare the lock removal case"))?;
        let (holder_pid, editor_pid) = (backend_pid(&mut holder)?, backend_pid(&mut editor)?);
        let mut guard = holder
            .transaction()
            .map_err(safe("start the lock holder"))?;
        guard
            .batch_execute(&format!(
                "SELECT 1 FROM {schema}.settings WHERE key = 'postgres_write_lock' FOR UPDATE"
            ))
            .map_err(safe("hold the settings row before its removal"))?;
        let held_after_removal = thread::scope(|scope| -> Result<bool, String> {
            let pending = scope.spawn(move || -> Result<bool, String> {
                let mut edit = editor
                    .transaction()
                    .map_err(safe("start the metadata edit"))?;
                edit.batch_execute(&statement)
                    .map_err(safe("apply the metadata edit"))?;
                let has_lock = edit
                    .query_one(
                        &format!(
                            "SELECT EXISTS (SELECT 1 FROM {schema}.settings
                         WHERE key = 'postgres_write_lock')"
                        ),
                        &[],
                    )
                    .map_err(safe("check the settings row inside the metadata edit"))?
                    .try_get(0)
                    .map_err(safe("read the settings row check"))?;
                edit.commit().map_err(safe("commit the metadata edit"))?;
                Ok(has_lock)
            });
            let waited = waits_on_connection(&mut observer, holder_pid, editor_pid, || {
                pending.is_finished()
            })?;
            guard
                .batch_execute(&format!(
                    "DELETE FROM {schema}.settings WHERE key = 'postgres_write_lock'"
                ))
                .map_err(safe("remove the row while the metadata edit waits"))?;
            guard
                .commit()
                .map_err(safe("commit the lock row removal"))?;
            let has_lock = pending
                .join()
                .map_err(|_| "the metadata editor stopped")??;
            assert!(waited, "metadata edit did not wait for the row holder");
            Ok(has_lock)
        })?;
        restored.push(held_after_removal);
    }
    assert_eq!(restored, [true, true], "metadata edits require a lock row");
    holder
        .batch_execute(&format!(
            "CREATE FUNCTION {schema}.skip_lock_update() RETURNS trigger
             LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE TRIGGER skip_lock_update BEFORE UPDATE ON {schema}.settings
             FOR EACH ROW EXECUTE FUNCTION {schema}.skip_lock_update()"
        ))
        .map_err(safe("suppress the settings row update"))?;
    assert_eq!(
        sqlstate(holder.batch_execute(&format!(
            "UPDATE {schema}.meta SET value = value WHERE key = 'store_id'"
        )))
        .as_deref(),
        Some(SERIALIZATION_FAILURE),
    );
    Ok(())
}

#[test]
fn an_invalid_schema_name_is_refused_before_connecting() {
    assert!(
        migrate(&Config::new(), NoTls, "invalid.schema") == Err(MigrateError::InvalidSchemaName),
        "migration did not refuse the schema name before connecting"
    );
}

#[test]
fn the_same_schema_name_has_a_lock_in_each_database() -> TestResult {
    use crate::connect::url_of;
    use board_store_postgres::{Endpoint, TlsMode};

    let workspace = Workspace::new()?;
    let mut admin = workspace.admin()?;
    let name = format!("{}_db", workspace.schema);
    admin
        .batch_execute(&format!("CREATE DATABASE {name} TEMPLATE template0"))
        .map_err(safe("create the second test database"))?;
    let mut database = TemporaryDatabase { admin, name };
    let config = workspace.runtime_config();
    let mut other_config = config.clone();
    other_config.dbname(&database.name);
    let first = Endpoint::new(&url_of(&config)?, TlsMode::Disable, None)?
        .lock_workspace(&workspace.schema)?;
    let second = Endpoint::new(&url_of(&other_config)?, TlsMode::Disable, None)?
        .lock_workspace(&workspace.schema)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ended = rt.block_on(async { (first.release().await, second.release().await) });
    assert_eq!(ended, (false, false));
    database.remove()?;
    Ok(())
}

#[test]
fn a_non_utf8_database_is_refused_before_creating_tables() -> TestResult {
    let mut config = server_config()?;
    let mut admin = connect(&config, "connect to create a LATIN1 database")?;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = format!("fbt_latin1_{}_{nanos}", std::process::id());
    admin
        .batch_execute(&format!(
            "CREATE DATABASE {name} TEMPLATE template0 ENCODING 'LATIN1' \
             LC_COLLATE 'C' LC_CTYPE 'C' LOCALE_PROVIDER libc"
        ))
        .map_err(safe("create a LATIN1 database"))?;
    config.dbname(&name);
    let mut database = TemporaryDatabase { admin, name };
    let mut client = connect(&config, "connect to the LATIN1 database")?;
    client
        .batch_execute("CREATE SCHEMA workspace; CREATE TABLE workspace.migration_lock ()")
        .map_err(safe("provision the workspace"))?;
    assert!(
        migrate(&config, NoTls, "workspace") == Err(MigrateError::UnsupportedEncoding),
        "migration must reject a database without UTF8 encoding"
    );
    assert_eq!(
        open_runtime(&mut client, "workspace", None),
        Err(RuntimeOpenError::UnsupportedEncoding)
    );
    config.options("-c log_parameter_max_length=-1");
    assert_eq!(
        PgStore::open(&config, NoTls, "workspace", None).unwrap_err(),
        RuntimeOpenError::UnsupportedEncoding,
        "store open must refuse the encoding before parameter logging"
    );
    assert!(
        tables(&mut client, "workspace")?.is_empty(),
        "the rejected migration created application tables"
    );
    drop(client);
    database.remove()?;
    Ok(())
}

#[test]
fn a_fresh_workspace_migrates_once_and_keeps_its_store_id() -> TestResult {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    let non_superuser: bool = migrator
        .query_one(
            "SELECT NOT rolsuper FROM pg_catalog.pg_roles WHERE rolname = CURRENT_USER",
            &[],
        )
        .map_err(safe("check the migrator role"))?
        .try_get(0)
        .map_err(safe("read the migrator role check"))?;
    assert!(non_superuser, "the test migrator must not be a superuser");
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    let first = meta(&mut migrator, &workspace.schema)?;
    let postgres = CURRENT_VERSION.to_string();
    let sqlite = SCHEMA_VERSION.to_string();
    assert_eq!(first.get("postgres_schema"), Some(&postgres));
    assert_eq!(first.get("sqlite_schema"), Some(&sqlite));
    first
        .get("store_id")
        .ok_or("no store_id")?
        .parse::<StoreId>()
        .map_err(|_| "store_id is not a valid store id")?;
    assert!(first.len() == 3, "meta does not have exactly three rows");
    let indexes = migrator
        .query(
            "SELECT indexname::text FROM pg_catalog.pg_indexes \
             WHERE schemaname = $1 AND tablename = 'item_waits'",
            &[&workspace.schema],
        )
        .map_err(safe("list wait indexes"))?;
    for name in ["item_waits_active_key", "item_waits_active_agent_rank"] {
        assert!(
            indexes.iter().any(|row| row.get::<_, String>(0) == name),
            "missing wait index {name}"
        );
    }
    assert!(
        tables(&mut migrator, &workspace.schema)? == PORTED,
        "the workspace schema does not hold exactly the ported tables"
    );

    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    assert!(
        meta(&mut migrator, &workspace.schema)? == first,
        "a second migration changed meta"
    );
    Ok(())
}

#[test]
fn a_nonempty_fresh_workspace_is_refused_without_changes() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!("CREATE TABLE {schema}.unrelated ()"))
        .map_err(safe("create an unrelated table"))?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaNotEmpty),
        "migration accepted a nonempty fresh schema"
    );
    assert!(
        tables(&mut migrator, schema)? == ["unrelated"],
        "migration changed a nonempty fresh schema"
    );
    Ok(())
}

#[test]
fn a_version_one_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = version_one_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&insert_agent(schema, "agent_a", "Alice", 1))
        .map_err(safe("insert a version 1 agent"))?;
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.events (seq, tag, at, actor, actor_name, kind, data) \
                VALUES (1, 1, 1, 'agent_a', 'Alice', 'agent_registered', '{{}}'); \
             INSERT INTO {schema}.messages (id, recipient, body, kind, created_at, data) \
                VALUES ('message_a', 'agent_a', 'fixture message', 'message', 1, '{{}}'); \
             INSERT INTO {schema}.inbox_events (recipient, seq, tag, at, kind, data) \
                VALUES ('agent_a', 1, 1, 1, 'message_received', '{{}}');"
        ))
        .map_err(safe("insert version 1 replica rows"))?;
    let replica_rows = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query_one(
                &format!(
                    "SELECT ARRAY[(SELECT to_jsonb(agent)::text FROM {schema}.agents agent), \
                                  (SELECT (to_jsonb(event) - 'client_session')::text FROM {schema}.events event), \
                                  (SELECT to_jsonb(message)::text FROM {schema}.messages message), \
                                  (SELECT to_jsonb(inbox)::text FROM {schema}.inbox_events inbox)]"
                ),
                &[],
            )
            .map_err(safe("query the replica rows"))?
            .try_get(0)
            .map_err(safe("read the replica rows"))
    };
    let before = replica_rows(&mut migrator)?;
    let mut expected_meta = meta(&mut migrator, schema)?;
    expected_meta.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected_meta.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());

    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert!(
            meta(&mut migrator, schema)? == expected_meta,
            "migration changed more than the schema versions"
        );
        assert!(
            replica_rows(&mut migrator)? == before,
            "migration changed existing replica rows"
        );
        let session_null: bool = migrator
            .query_one(
                &format!("SELECT client_session IS NULL FROM {schema}.events"),
                &[],
            )
            .map_err(safe("query client_session after v1 upgrade"))?
            .try_get(0)
            .map_err(safe("read client_session after v1 upgrade"))?;
        assert!(session_null, "existing event client_session must be NULL");
        assert!(
            tables(&mut migrator, schema)? == PORTED,
            "the upgraded workspace does not hold exactly the ported tables"
        );
    }
    Ok(())
}

#[test]
fn a_corrupt_version_one_workspace_is_not_upgraded() -> TestResult {
    let workspace = version_one_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!(
            "ALTER TABLE {schema}.agents DROP CONSTRAINT agents_pkey CASCADE"
        ))
        .map_err(safe("drop the version 1 primary key"))?;
    let prior_meta = meta(&mut migrator, schema)?;
    let prior_tables = tables(&mut migrator, schema)?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "migration accepted a corrupt version 1 workspace"
    );
    assert!(
        meta(&mut migrator, schema)? == prior_meta,
        "metadata changed"
    );
    assert!(
        tables(&mut migrator, schema)? == prior_tables,
        "tables changed"
    );
    Ok(())
}

#[test]
fn a_version_two_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = version_two_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&insert_agent(schema, "agent_a", "Alice", 1))
        .map_err(safe("insert a version 2 agent"))?;
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.hook_cursors (agent, session, seq) VALUES ('agent_a', 's1', 7)"
        ))
        .map_err(safe("insert a version 2 hook cursor"))?;

    let existing_rows = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query_one(
                &format!(
                    "SELECT ARRAY[(SELECT to_jsonb(agent)::text FROM {schema}.agents agent), \
                                  (SELECT to_jsonb(hook)::text FROM {schema}.hook_cursors hook)]"
                ),
                &[],
            )
            .map_err(safe("query the version 2 rows"))?
            .try_get(0)
            .map_err(safe("read the version 2 rows"))
    };
    let before = existing_rows(&mut migrator)?;
    let mut expected_meta = meta(&mut migrator, schema)?;
    expected_meta.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected_meta.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());

    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert!(
            meta(&mut migrator, schema)? == expected_meta,
            "the version 2 migration changed more than the schema versions"
        );
        assert!(
            existing_rows(&mut migrator)? == before,
            "the version 2 migration changed existing rows"
        );
        assert!(
            tables(&mut migrator, schema)? == PORTED,
            "the version 2 migration did not leave exactly the ported tables"
        );
    }
    Ok(())
}

#[test]
fn a_corrupt_version_two_workspace_is_not_upgraded() -> TestResult {
    let workspace = version_two_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!("DROP INDEX {schema}.deliveries_live_head_lane"))
        .map_err(safe("drop a version 2 index"))?;
    let before_meta = meta(&mut migrator, schema)?;
    let before_tables = tables(&mut migrator, schema)?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "migration accepted a corrupt version 2 workspace"
    );
    assert!(
        meta(&mut migrator, schema)? == before_meta,
        "the refused version 2 upgrade changed metadata"
    );
    assert!(
        tables(&mut migrator, schema)? == before_tables,
        "the refused version 2 upgrade changed the tables"
    );
    Ok(())
}

#[test]
fn a_version_two_workspace_with_a_noncanonical_marker_is_not_upgraded() -> TestResult {
    let workspace = version_two_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!(
            "UPDATE {schema}.meta SET value = '02' WHERE key = 'postgres_schema'"
        ))
        .map_err(safe("set a noncanonical version 2 marker"))?;
    let before_meta = meta(&mut migrator, schema)?;
    let before_tables = tables(&mut migrator, schema)?;
    let result = migrate(&workspace.migrator_config(), NoTls, schema);
    assert!(
        meta(&mut migrator, schema)? == before_meta,
        "the version 2 migration changed metadata with a noncanonical marker"
    );
    assert!(
        tables(&mut migrator, schema)? == before_tables,
        "the version 2 migration changed tables with a noncanonical marker"
    );
    assert!(
        result == Err(MigrateError::SchemaCorrupt),
        "the version 2 migration did not reject a noncanonical marker"
    );
    Ok(())
}

fn version_three_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = version_two_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut setup = migrator
        .transaction()
        .map_err(safe("start version 3 setup"))?;
    setup
        .batch_execute(&format!(
            "SET LOCAL search_path TO {schema}, pg_catalog, pg_temp"
        ))
        .map_err(safe("set the version 3 search path"))?;
    setup
        .batch_execute(include_str!("../../migrations/0003_boards_and_catalog.sql"))
        .map_err(safe("apply migration 0003"))?;
    setup
        .batch_execute("UPDATE meta SET value = '3' WHERE key = 'postgres_schema'")
        .map_err(safe("write version 3 metadata"))?;
    setup.commit().map_err(safe("commit version 3 setup"))?;
    workspace.grant_v3_runtime_access()?;
    Ok(workspace)
}

fn version_four_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = version_three_workspace()?;
    let schema = &workspace.schema;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "{}\nUPDATE {schema}.meta SET value = '4' WHERE key = 'postgres_schema';",
            include_str!("../../migrations/0004_board_slug_triggers.sql")
                .replace("\"__workspace__\"", &format!("\"{schema}\""))
        ))
        .map_err(safe("apply migration 0004"))?;
    Ok(workspace)
}

#[test]
fn a_version_four_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = version_four_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    let run = |client: &mut Client, sql: &str| {
        client
            .batch_execute(&sql.replace("{schema}", schema))
            .map_err(safe("seed the version 4 rows"))
    };
    run(
        &mut migrator,
        "INSERT INTO {schema}.statuses (id, board_id, kind, name, category, position, data)
             VALUES ('status_a', 'board_a', 'task', 'Open', 'active', 1, '{}');
         INSERT INTO {schema}.events (seq, tag, at, actor, actor_name, kind, data)
             VALUES (7, 9, 11, 'agent_a', 'Alice', 'board_created', '{}');
         INSERT INTO {schema}.settings VALUES ('postgres_write_lock', 'existing');",
    )?;
    let snapshot = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query_one(
                &format!(
                    "SELECT ARRAY[(SELECT to_jsonb(b)::text FROM {schema}.boards b),
                                   (SELECT to_jsonb(a)::text FROM {schema}.agents a),
                                   (SELECT to_jsonb(s)::text FROM {schema}.statuses s),
                                   (SELECT (to_jsonb(e) - 'client_session')::text FROM {schema}.events e),
                                   (SELECT to_jsonb(l)::text FROM {schema}.settings l)]"
                ),
                &[],
            )
            .map_err(safe("query the version 4 rows"))?
            .try_get(0)
            .map_err(safe("read the version 4 rows"))
    };
    let before = snapshot(&mut migrator)?;
    let mut expected_meta = meta(&mut migrator, schema)?;
    expected_meta.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected_meta.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());
    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert!(
            meta(&mut migrator, schema)? == expected_meta,
            "expected only the schema versions to change"
        );
        assert!(
            snapshot(&mut migrator)? == before,
            "migration changed version 4 data"
        );
        let session_null: bool = migrator
            .query_one(
                &format!("SELECT client_session IS NULL FROM {schema}.events"),
                &[],
            )
            .map_err(safe("query client_session after v4 upgrade"))?
            .try_get(0)
            .map_err(safe("read client_session after v4 upgrade"))?;
        assert!(session_null, "existing event client_session must be NULL");
    }
    Ok(())
}

fn version_five_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = version_four_workspace()?;
    let schema = &workspace.schema;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "{}\nUPDATE {schema}.meta SET value = '5' WHERE key = 'postgres_schema';",
            include_str!("../../migrations/0005_items_comments_attachments_wiki.sql")
                .replace("\"__workspace__\"", &format!("\"{schema}\""))
        ))
        .map_err(safe("apply migration 0005"))?;
    Ok(workspace)
}

#[test]
fn a_version_seven_workspace_indexes_existing_events_by_actor() -> TestResult {
    let workspace = version_five_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!(
            "{}\nUPDATE {schema}.meta SET value = '6' WHERE key = 'postgres_schema';",
            include_str!("../../migrations/0006_client_session.sql")
                .replace("\"__workspace__\"", &format!("\"{schema}\""))
        ))
        .map_err(safe("apply migration 0006"))?;
    migrator
        .batch_execute(&format!(
            "{}\nUPDATE {schema}.meta SET value = '7' WHERE key = 'postgres_schema';",
            include_str!("../../migrations/0007_favorites.sql")
                .replace("\"__workspace__\"", &format!("\"{schema}\""))
        ))
        .map_err(safe("apply migration 0007"))?;
    seed_slug_owner(&mut migrator, schema)?;
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.events (seq, tag, at, actor, actor_name, kind, data)
             VALUES (12, 13, 14, 'agent_a', 'Alice', 'board_created', '{{}}')"
        ))
        .map_err(safe("seed the version 7 event"))?;
    let mut expected = meta(&mut migrator, schema)?;
    expected.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());
    migrate(&workspace.migrator_config(), NoTls, schema)?;
    assert_eq!(meta(&mut migrator, schema)?, expected);
    let indexed: bool = migrator
        .query_one(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM {schema}.events WHERE actor='agent_a' AND seq=12)
                    AND to_regclass('{schema}.events_actor') IS NOT NULL"
            ),
            &[],
        )
        .map_err(safe("query indexed event"))?
        .try_get(0)
        .map_err(safe("read indexed event"))?;
    assert!(indexed);
    Ok(())
}

fn predecessor_workspace(version: i64) -> Result<Workspace, Box<dyn Error>> {
    let workspace = version_five_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut steps = BTreeMap::new();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))? {
        let path = entry?.path();
        let name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or("name")?;
        let (number, _) = name.split_once('_').ok_or("step")?;
        let number = number.parse::<i64>()?;
        if (6..=version).contains(&number) {
            steps.insert(number, path);
        }
    }
    assert!(steps.keys().copied().eq(6..=version));
    for (number, path) in steps {
        let sql =
            std::fs::read_to_string(path)?.replace("\"__workspace__\"", &format!("\"{schema}\""));
        migrator
            .batch_execute(&format!(
                "{sql}\nUPDATE {schema}.meta SET value='{number}' WHERE key='postgres_schema';"
            ))
            .map_err(safe("apply the predecessor migration"))?;
    }
    Ok(workspace)
}

#[test]
fn wait_upgrade_keeps_active_identity_and_recipient_key() -> TestResult {
    check_wait_upgrade(WaitUpgrade::Copy)
}

#[test]
fn wait_upgrade_refuses_parameter_logging() -> TestResult {
    check_wait_upgrade(WaitUpgrade::Logging)
}

#[test]
fn wait_upgrade_rolls_back_inconsistent_rows() -> TestResult {
    check_wait_upgrade(WaitUpgrade::Rollback)
}

#[derive(Clone, Copy)]
enum WaitUpgrade {
    Copy,
    Logging,
    Rollback,
}

fn check_wait_upgrade(case: WaitUpgrade) -> TestResult {
    let workspace = predecessor_workspace(8)?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let asker = AgentId::new();
    let recipient = AgentId::new();
    let board = board_core::BoardId::new();
    let status = board_core::StatusId::new();
    let item = ItemId::Task(board_core::TaskId::new());
    let wait = board_core::WaitId::new();
    let title = format!("item-title-{wait}");
    let question = format!("wait-question-{wait}");
    let card = serde_json::json!({
        "id": item, "kind": "task", "board_id": board, "number": 1, "status_id": status,
        "title": title, "rank": "a0", "version": 2, "created_at": 1, "updated_at": 2,
        "status_changed_at": 1, "created_by": {"id": asker, "name": "asker"},
        "waiting_by": {"id": asker, "name": "asker"}, "wait_id": wait,
        "waiting_on": {"id": recipient, "name": "recipient"},
        "waiting_question": question, "waiting_since": 2
    });
    let detail: board_core::ItemDetail = serde_json::from_value(card)?;
    let owner = insert_agent(schema, &asker.to_string(), "asker", 1);
    let target = insert_agent(schema, &recipient.to_string(), "recipient", 2);
    migrator
        .batch_execute(&format!(
            "{owner}; {target};
             INSERT INTO {schema}.boards (id,slug,name,description,instructions,instructions_version,
                 version,created_by,created_at,updated_at,data)
                 VALUES ('{board}','waits','Waits','','',1,1,'{asker}',1,1,'{{}}');
             INSERT INTO {schema}.statuses (id,board_id,kind,name,category,position,data)
                 VALUES ('{status}','{board}','task','Open','active',1,'{{}}')"
        ))
        .map_err(safe("seed wait participants"))?;
    let variant = |number, since: Option<i64>| {
        let mut other = detail.clone();
        other.card.id = ItemId::Task(board_core::TaskId::new());
        other.card.number = number;
        other.card.wait_id = Some(board_core::WaitId::new());
        other.card.waiting_since = since.map(Timestamp);
        other.card.updated_at = Timestamp(since.unwrap_or(40));
        other
    };
    let mut structured = variant(2, Some(12));
    structured.card.waiting_question = Some("é".repeat(501));
    structured.card.waiting_questions = Some(serde_json::from_value(serde_json::json!([
        {"id":"scope", "header":"Scope", "question":"Which items?"}
    ]))?);
    let expired = variant(3, Some(23));
    let sparse = variant(4, None);
    let rows = [&detail, &structured, &expired, &sparse];
    let insert = format!(
        "INSERT INTO {schema}.items (id,board_id,kind,status_id,number,title,description,
         priority,rank,version,comment_count,created_by,created_by_name,created_at,updated_at,
         status_changed_at,waiting_on,waiting_by,waiting_question,waiting_since,card,data)
         VALUES ($1,'{board}','task','{status}',$2,$3,'',0,'a0',2,0,'{asker}',
         'asker',1,$4,1,'{recipient}','{asker}',$5,$6,$7,$8)"
    );
    for legacy in rows {
        let card = &legacy.card;
        migrator
            .execute(
                &insert,
                &[
                    &card.id.to_string(),
                    &i64::try_from(card.number)?,
                    &title,
                    &card.updated_at.0,
                    &card.waiting_question,
                    &card.waiting_since.map(|time| time.0),
                    &serde_json::to_string(card)?,
                    &serde_json::to_string(legacy)?,
                ],
            )
            .map_err(safe("seed active wait"))?;
    }
    let snapshot = serde_json::json!({
        "agent":expired.card.waiting_on, "asker":expired.card.waiting_by,
        "question":question, "wait_id":expired.card.wait_id
    });
    let event = serde_json::json!({"changes":[{
        "field":"waiting_on", "from":snapshot, "to":snapshot, "target_expired":true
    }]});
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.events (seq,tag,at,board_id,item_id,actor_name,kind,data)
                 VALUES (1,2,24,'{board}',$1,'system','item_updated',$2)"
            ),
            &[&expired.card.id.to_string(), &event.to_string()],
        )
        .map_err(safe("seed expired target"))?;
    let mut expected = meta(&mut migrator, schema)?;
    if matches!(case, WaitUpgrade::Rollback) {
        let mut ordered = rows;
        ordered.sort_by_key(|row| row.card.id.to_string());
        let mut second = ordered[1].clone();
        let original = |client: &mut Client| {
            client
                .query_one(
                    &format!("SELECT json_agg(i ORDER BY id)::text FROM {schema}.items i"),
                    &[],
                )
                .map(|row| row.get::<_, String>(0))
                .map_err(safe("snapshot waiting items"))
        };
        let duplicate = MigrateError::Database {
            sqlstate: Some("23505".into()),
        };
        for (target, error) in [(asker, MigrateError::SchemaCorrupt), (recipient, duplicate)] {
            if target == recipient {
                second.card.wait_id = ordered[0].card.wait_id;
            }
            migrator
                .execute(
                    &format!(
                        "UPDATE {schema}.items SET waiting_on=$1, card=$2, data=$3 WHERE id=$4"
                    ),
                    &[
                        &target.to_string(),
                        &serde_json::to_string(&second.card)?,
                        &serde_json::to_string(&second)?,
                        &second.card.id.to_string(),
                    ],
                )
                .map_err(safe("seed inconsistent second row"))?;
            let before = original(&mut migrator)?;
            assert_eq!(
                migrate(&workspace.migrator_config(), NoTls, schema),
                Err(error),
                "wait upgrade must refuse the inconsistent second row"
            );
            assert_eq!(meta(&mut migrator, schema)?, expected);
            assert!(
                !tables(&mut migrator, schema)?
                    .iter()
                    .any(|table| table == "item_waits")
            );
            assert!(
                original(&mut migrator)? == before,
                "failed wait upgrade must restore every source row"
            );
        }
        return Ok(());
    }
    if matches!(case, WaitUpgrade::Logging) {
        let config = workspace.migrator_config();
        let role = config.get_user().ok_or("no migrator role")?;
        workspace
            .admin()?
            .batch_execute(&format!(
                "ALTER ROLE {role} SET log_parameter_max_length = -1"
            ))
            .map_err(safe("configure the migrator role"))?;
        assert_eq!(
            migrate(&config, NoTls, schema),
            Err(MigrateError::ParameterLogging),
            "wait upgrade must refuse parameter logging"
        );
        assert_eq!(meta(&mut migrator, schema)?, expected);
        assert!(
            !tables(&mut migrator, schema)?
                .iter()
                .any(|table| table == "item_waits")
        );
        return Ok(());
    }
    let capture = board_store_postgres::store_tests::capture_logs()?;
    let start = capture.text().len();
    expected.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());
    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert_eq!(meta(&mut migrator, schema)?, expected);
        assert!(
            tables(&mut migrator, schema)?
                .iter()
                .any(|table| table == "item_waits"),
            "upgrade must backfill active waits"
        );
        let row = migrator
            .query_one(
                &format!(
                    "SELECT wait_id FROM {schema}.item_waits WHERE item_id='{item}' AND \
                     agent_id='{recipient}' AND asker_id='{asker}' AND state='active' AND since=2"
                ),
                &[],
            )
            .map_err(safe("read migrated recipient"))?;
        assert_eq!(row.get::<_, String>(0), wait.to_string());
    }
    let log = capture.text();
    let upgrade = &log[start..];
    assert!(upgrade.contains("executing statement"));
    assert!(
        !upgrade.contains(&title) && !upgrade.contains(&question),
        "wait upgrade must hide private bind values"
    );
    let duplicate = migrator.execute(
        &format!(
            "INSERT INTO {schema}.item_waits (wait_id,item_id,board_id,item_number,agent_id,
             asker_id,state,question,since,data) SELECT $1,item_id,board_id,item_number,agent_id,
             $2,state,question,since,data FROM {schema}.item_waits WHERE wait_id='{wait}'"
        ),
        &[
            &board_core::WaitId::new().to_string(),
            &AgentId::new().to_string(),
        ],
    );
    assert_eq!(sqlstate(duplicate).as_deref(), Some(UNIQUE_VIOLATION));
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
        waiting_on: Some(recipient),
        ..board_store::ItemSearch::default()
    });
    let page = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(store.find_items(query, board_core::PageRequest::first()))?;
    let ids: Vec<_> = page.items.iter().map(|card| card.id).collect();
    assert_eq!(ids, rows.map(|legacy| legacy.card.id));
    for legacy in rows {
        let source = &legacy.card;
        let row = migrator
            .query_one(
                &format!(
                    "SELECT i.waiting_since,w.since,i.card,i.data,w.target_expired,w.data
                     FROM {schema}.items i JOIN {schema}.item_waits w ON w.item_id=i.id
                     WHERE i.id=$1 AND w.wait_id=$2 AND w.item_number=i.number AND w.state='active'"
                ),
                &[
                    &source.id.to_string(),
                    &source.wait_id.ok_or("wait")?.to_string(),
                ],
            )
            .map_err(safe("read projected wait"))?;
        let card: board_core::ItemCard = serde_json::from_str(row.get(2))?;
        let detail: board_core::ItemDetail = serde_json::from_str(row.get(3))?;
        let data: serde_json::Value = serde_json::from_str(row.get(5))?;
        let questions = serde_json::to_value(&source.waiting_questions)?;
        assert_eq!(data["questions"], questions);
        assert_eq!(card, detail.card, "wait detail must match the card");
        assert_eq!(card.waits.len(), 1, "missing migrated wait entry");
        let entry = &card.waits[0];
        let since = source.waiting_since.unwrap_or(source.updated_at);
        assert_eq!(Some(entry.wait_id), source.wait_id);
        assert_eq!(Some(&entry.agent), source.waiting_on.as_ref());
        assert_eq!(entry.asker, source.waiting_by);
        assert_eq!(entry.since, since);
        assert_eq!(card.waiting_since, Some(since));
        assert_eq!(row.get::<_, i64>(1), since.0);
        let full = source.waiting_question.as_deref().ok_or("question")?;
        let preview = board_core::wait_question_preview(full);
        assert_eq!(entry.question_preview, preview.0);
        assert_eq!(entry.question_truncated, preview.1);
        assert_eq!(entry.question_count, (source.number == 2).then_some(1));
        let marked = source.number == 3;
        assert_eq!(entry.target_expired, marked, "lost target expiry");
        assert_eq!(row.get::<_, i64>(4), i64::from(marked));
        let column: Option<i64> = row.get(0);
        assert_eq!(
            column,
            Some(since.0),
            "sparse wait column must match updated_at"
        );
    }
    Ok(())
}

#[test]
fn favorites_upgrade_keeps_workspace_and_private_head() -> TestResult {
    check_private_head(7)
}

#[test]
fn board_order_upgrade_keeps_workspace_and_private_head() -> TestResult {
    check_private_head(16)
}

#[test]
fn wait_upgrade_keeps_workspace_and_private_head() -> TestResult {
    check_private_head(8)
}

#[test]
fn event_scope_upgrade_keeps_workspace_and_private_head() -> TestResult {
    check_private_head(9)
}

#[test]
fn trgm_upgrade_keeps_workspace_and_private_head() -> TestResult {
    check_private_head(10)
}

#[test]
fn a_version_ten_workspace_upgrades_and_trgm_index_exists() -> TestResult {
    let workspace = predecessor_workspace(10)?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let before_id: String = migrator
        .query_one(
            &format!("SELECT value FROM {schema}.meta WHERE key = 'store_id'"),
            &[],
        )
        .map_err(safe("read store_id before upgrade"))?
        .try_get(0)
        .map_err(safe("extract store_id before upgrade"))?;
    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
    }
    let after_id: String = migrator
        .query_one(
            &format!("SELECT value FROM {schema}.meta WHERE key = 'store_id'"),
            &[],
        )
        .map_err(safe("read store_id after upgrade"))?
        .try_get(0)
        .map_err(safe("extract store_id after upgrade"))?;
    assert_eq!(before_id, after_id, "upgrade must preserve store_id");
    let index_exists: bool = migrator
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_indexes
              WHERE schemaname = $1
                AND tablename = 'items'
                AND indexname = 'items_title_trgm')",
            &[&schema],
        )
        .map_err(safe("check the trgm index"))?
        .try_get(0)
        .map_err(safe("read trgm index check"))?;
    assert!(index_exists, "migration must create items_title_trgm");
    Ok(())
}

#[test]
fn a_version_eleven_workspace_upgrades_and_title_fold_exists() -> TestResult {
    let workspace = predecessor_workspace(11)?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.statuses (id, board_id, kind, name, category, position, data)
             VALUES ('status_v11', 'board_a', 'task', 'Open', 'active', 1, '{{}}');
             INSERT INTO {schema}.items
                 (id, board_id, kind, status_id, number, title, description, priority, rank,
                  version, comment_count, created_by, created_by_name, created_at, updated_at,
                  status_changed_at, card, data)
             VALUES ('item_v11', 'board_a', 'task', 'status_v11', 1,
                     'Ops \u{00dc}BERSICHT rota', '', 0, 'a', 1, 0, 'agent_a', 'Alice',
                     1, 1, 1, '{{}}', '{{}}')"
        ))
        .map_err(safe("seed v11 unicode item"))?;
    let before_id: String = migrator
        .query_one(
            &format!("SELECT value FROM {schema}.meta WHERE key = 'store_id'"),
            &[],
        )
        .map_err(safe("read store_id before upgrade"))?
        .try_get(0)
        .map_err(safe("extract store_id before upgrade"))?;
    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
    }
    let after_id: String = migrator
        .query_one(
            &format!("SELECT value FROM {schema}.meta WHERE key = 'store_id'"),
            &[],
        )
        .map_err(safe("read store_id after upgrade"))?
        .try_get(0)
        .map_err(safe("extract store_id after upgrade"))?;
    assert_eq!(before_id, after_id, "upgrade must preserve store_id");
    let folded: String = migrator
        .query_one(
            &format!("SELECT title_fold FROM {schema}.items WHERE id = 'item_v11'"),
            &[],
        )
        .map_err(safe("read backfilled title_fold"))?
        .try_get(0)
        .map_err(safe("extract backfilled title_fold"))?;
    assert_eq!(
        folded, "ops \u{00fc}bersicht rota",
        "upgrade must backfill Unicode lowercase title_fold"
    );
    Ok(())
}

/// Builds a predecessor with the GIN index that the migrator adds after title backfill.
fn title_fold_workspace(version: i64) -> Result<Workspace, Box<dyn Error>> {
    let workspace = predecessor_workspace(version)?;
    let schema = &workspace.schema;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "DO $$ DECLARE trgm_ns text; BEGIN \
             SELECT n.nspname::text INTO trgm_ns FROM pg_extension e \
             JOIN pg_namespace n ON n.oid = e.extnamespace WHERE e.extname = 'pg_trgm'; \
             EXECUTE format('CREATE INDEX items_title_trgm ON \"{schema}\".items USING gin (title_fold %I.gin_trgm_ops)', trgm_ns); \
             END $$;"
        ))
        .map_err(safe("create v12 title_fold trgm index"))?;
    Ok(workspace)
}

#[test]
fn board_appearance_upgrade_and_downgrade_guards() -> TestResult {
    let workspace = title_fold_workspace(13)?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    let step = include_str!("../../../../docs/postgres.md")
        .split_once("### Downgrade from version 13 to version 12")
        .and_then(|(_, after)| after.split_once("```sql\n"))
        .and_then(|(_, after)| after.split_once("```"))
        .ok_or("documented downgrade SQL")?
        .0
        .replace(r#""__workspace__""#, &format!(r#""{schema}""#));
    let markers = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query(
                &format!("SELECT value FROM {schema}.meta ORDER BY key"),
                &[],
            )
            .map_err(safe("read schema markers"))?
            .iter()
            .map(|row| row.try_get(0).map_err(safe("extract schema marker")))
            .collect()
    };
    migrator.batch_execute(&format!(
        r#"INSERT INTO {schema}.idempotency (agent,key,method,fingerprint,result,cursor,created_at)
           VALUES ('agent_a','hosted','create_board','fingerprint',
                   'hosted:{{"payload":{{"board":{{"id":"brd_test"}}}}}}','cursor',1)"#
    )).map_err(safe("seed hosted replay without appearance"))?;
    let before = markers(&mut migrator)?;
    for sql in [
        format!(r##"UPDATE {schema}.boards SET data='{{"color":"#112233"}}'"##),
        format!(
            r#"INSERT INTO {schema}.events (seq, tag, at, actor_name, kind, data) VALUES
            (1, 1, 1, 'Alice', 'board_updated', '{{"changes":[{{"field":"color"}}]}}')"#
        ),
        format!(
            r#"INSERT INTO {schema}.idempotency (agent,key,method,fingerprint,result,cursor,created_at)
            VALUES ('agent_a','key','create_board','fingerprint','{{"board":{{"id":"brd_test","icon":"folder"}}}}','cursor',1)"#
        ),
        format!(
            r#"UPDATE {schema}.idempotency
            SET result='hosted:{{"payload":{{"board":{{"id":"brd_test","icon":"folder"}}}}}}'
            WHERE key='hosted'"#
        ),
    ] {
        migrator
            .batch_execute(&format!("BEGIN; {sql}"))
            .map_err(safe("seed appearance data"))?;
        // Run the documented checks in the transaction containing the fixture.
        let error = migrator
            .batch_execute(step.trim_start().strip_prefix("BEGIN;").ok_or("BEGIN")?)
            .err()
            .ok_or("downgrade accepted appearance data")?;
        assert_eq!(
            error.as_db_error().map(postgres::error::DbError::message),
            Some("board appearance data must be absent")
        );
        migrator
            .batch_execute("ROLLBACK")
            .map_err(safe("roll back refused downgrade"))?;
        assert_eq!(markers(&mut migrator)?, before);
    }
    let plain = r#"{"item":{"fields":{"id":"brd_fixture","icon":"folder","color":"blue"}}}"#;
    let hosted = format!(r#"hosted:{{"payload":{plain}}}"#);
    migrator.execute(
        &format!("INSERT INTO {schema}.idempotency (agent,key,method,fingerprint,result,cursor,created_at)
                  VALUES ('agent_a','plain-item','create_item','fingerprint',$1,'cursor',1),
                         ('agent_a','hosted-item','create_item','fingerprint',$2,'cursor',1)"),
        &[&plain, &hosted],
    ).map_err(safe("seed item replay fields"))?;
    migrator
        .batch_execute(&step)
        .map_err(safe("downgrade to version 12"))?;
    let preserved = migrator
        .query(
            &format!(
                "SELECT result FROM {schema}.idempotency WHERE method='create_item' ORDER BY key"
            ),
            &[],
        )
        .map_err(safe("read preserved item replays"))?;
    assert_eq!(preserved.len(), 2);
    assert_eq!(preserved[0].get::<_, String>(0), hosted);
    assert_eq!(preserved[1].get::<_, String>(0), plain);
    assert_eq!(&markers(&mut migrator)?[..2], &["12", "49"]);
    assert!(migrator.batch_execute(&step).is_err());
    migrator
        .batch_execute("ROLLBACK")
        .map_err(safe("roll back wrong-version downgrade"))?;
    for expected in [12, CURRENT_VERSION] {
        let outcome = migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert_eq!(outcome.from_version, expected);
    }
    let after = markers(&mut migrator)?;
    assert_eq!(
        &after[..2],
        &[CURRENT_VERSION.to_string(), SCHEMA_VERSION.to_string()]
    );
    assert_eq!(after[2], before[2]);
    let data: String = migrator
        .query_one(&format!("SELECT data FROM {schema}.boards"), &[])
        .map_err(safe("read preserved board"))?
        .try_get(0)
        .map_err(safe("extract board JSON"))?;
    assert_eq!(data, "{}");
    Ok(())
}

fn downgrade_body(schema: &str, heading: &str) -> Result<String, Box<dyn Error>> {
    Ok(include_str!("../../../../docs/postgres.md")
        .split_once(heading)
        .and_then(|(_, after)| after.split_once("```sql\nBEGIN;"))
        .and_then(|(_, after)| after.split_once("COMMIT;"))
        .ok_or("documented downgrade SQL")?
        .0
        .replace("__workspace__", schema))
}

fn version_fifteen_fixture_sql(schema: &str) -> Result<String, Box<dyn Error>> {
    let board_order = downgrade_body(schema, "### Downgrade from version 17 to version 16")?;
    let owner_assignment = downgrade_body(schema, "### Downgrade from version 16 to version 15")?;
    Ok(board_order + &owner_assignment)
}

#[test]
fn owner_assignment_upgrade_preserves_legacy_activity() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (ctx, item) = rt.block_on(board_store::conformance::fixture_project_appearance(
        store.as_ref(),
    ))?;
    let owner = ctx.actor.id().ok_or("fixture actor")?;
    rt.block_on(store.set_owner(
        &ctx,
        item,
        board_core::SetOwner {
            owner: Some(owner),
            ..board_core::SetOwner::default()
        },
        board_core::Precondition::default(),
    ))?;
    drop(store);
    let mut migrator = workspace.migrator()?;
    let before = meta(&mut migrator, schema)?;
    let board_order = downgrade_body(schema, "### Downgrade from version 17 to version 16")?;
    migrator
        .batch_execute(&format!("BEGIN; {board_order} COMMIT;"))
        .map_err(safe("downgrade to version 16"))?;
    let predecessor = meta(&mut migrator, schema)?;
    let body = downgrade_body(schema, "### Downgrade from version 16 to version 15")?;
    let set_marker = format!("UPDATE {schema}.meta SET value=$1 WHERE key=$2");
    for (key, version) in [("postgres_schema", "17"), ("sqlite_schema", "54")] {
        let mut tx = migrator.transaction().map_err(safe("begin marker check"))?;
        tx.execute(&set_marker, &[&version, &key])
            .map_err(safe("set newer marker"))?;
        let error = tx
            .batch_execute(&body)
            .err()
            .ok_or("downgrade accepted a newer marker")?;
        assert_eq!(
            error.as_db_error().map(postgres::error::DbError::message),
            Some("this step needs postgres_schema 16 and sqlite_schema 53")
        );
        tx.rollback().map_err(safe("roll back refused downgrade"))?;
    }
    assert_eq!(meta(&mut migrator, schema)?, predecessor);
    migrator
        .batch_execute(&format!("BEGIN; {body} COMMIT;"))
        .map_err(safe("downgrade to version 15"))?;
    let upgraded = migrate(&workspace.migrator_config(), NoTls, schema)?;
    assert_eq!(upgraded.from_version, 15);
    assert_eq!(meta(&mut migrator, schema)?, before);
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let card = rt.block_on(store.get_item(item))?.value.card;
    assert_eq!(card.owner_assigned_at, None);
    assert_eq!(card.owner_active_at, Some(ctx.now));
    assert_eq!(card.owner_liveness_at(), Some(ctx.now));
    Ok(())
}

#[test]
fn project_appearance_downgrade_guards() -> TestResult {
    use board_store::conformance::{clear_fixture_project_appearance, fixture_project_appearance};

    let workspace = migrated()?;
    let schema = &workspace.schema;
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (ctx, styled) = rt.block_on(fixture_project_appearance(store.as_ref()))?;
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/postgres.md"
    ))?;
    let step = doc
        .split_once("### Downgrade from version 15 to version 14")
        .and_then(|(_, after)| after.split_once("```sql\n"))
        .and_then(|(_, after)| after.split_once("```"))
        .ok_or("documented downgrade SQL")?
        .0
        .replace("__workspace__", schema);
    let checks = step.trim_start().strip_prefix("BEGIN;").ok_or("BEGIN")?;
    let mut migrator = workspace.migrator()?;
    let before = meta(&mut migrator, schema)?;
    let v15 = version_fifteen_fixture_sql(schema)?;
    let mut refuse = |name: &str, seed: &str| -> TestResult {
        migrator
            .batch_execute(&format!("BEGIN; {v15}; {seed}"))
            .map_err(safe("seed appearance"))?;
        let error = migrator
            .batch_execute(checks)
            .err()
            .ok_or_else(|| format!("downgrade accepted {name}"))?;
        let reason = match name {
            "postgres_schema" | "sqlite_schema" => {
                "this step needs postgres_schema 15 and sqlite_schema 52"
            }
            _ => "project appearance data must be absent",
        };
        assert_eq!(
            error.as_db_error().map(postgres::error::DbError::message),
            Some(reason),
            "{name}"
        );
        migrator
            .batch_execute("ROLLBACK")
            .map_err(safe("roll back refusal"))?;
        assert_eq!(meta(&mut migrator, schema)?, before);
        Ok(())
    };
    refuse("configured project", "")?;
    rt.block_on(clear_fixture_project_appearance(
        store.as_ref(),
        &ctx,
        styled,
    ))?;
    refuse("cleared project", "")?;
    rt.block_on(store.delete_item(
        &ctx,
        styled,
        false,
        false,
        board_core::Precondition::default(),
    ))?;
    drop(store);

    let card = r#"{"id":"prj_fixture","kind":"project","icon":"folder"}"#;
    let event = |data: &str| {
        format!(
            "INSERT INTO {schema}.events(seq,tag,at,actor_name,kind,data) VALUES(100,7,11,'tester','item_updated','{data}')"
        )
    };
    let replay = |data: &str| format!("UPDATE {schema}.idempotency SET result='{data}'");
    let created = |data| event(data).replace("'item_updated'", "'item_created'");
    let color = r##"{"id":"prj_fixture","kind":"project","color":"#112233"}"##;
    #[rustfmt::skip]
    let cases = [
        ("postgres_schema", format!("UPDATE {schema}.meta SET value='14' WHERE key='postgres_schema'")),
        ("sqlite_schema", format!("UPDATE {schema}.meta SET value='51' WHERE key='sqlite_schema'")),
        ("current item", format!("UPDATE {schema}.items SET card='{card}'")),
        ("card color", format!("UPDATE {schema}.items SET card='{color}'")),
        ("data icon", format!("UPDATE {schema}.items SET data='{card}'")),
        ("data color", format!("UPDATE {schema}.items SET data='{color}'")),
        ("event card", event(&format!(r#"{{"item":{card}}}"#))),
        ("event color", event(&format!(r#"{{"item":{color}}}"#))),
        ("created change", created(r#"{"changes":[{"field":"icon","from":"folder"}]}"#)),
        ("set change", event(r#"{"changes":[{"field":"icon","to":"folder"}]}"#)),
        ("cleared change", event(r#"{"changes":[{"field":"icon","from":"folder","to":null}]}"#)),
        ("null change", event(r#"{"changes":[{"field":"color","from":null}]}"#)),
        ("null change target", event(r#"{"changes":[{"field":"color","to":null}]}"#)),
        ("plain replay", replay(card)),
        ("wrapped plain replay", replay(&format!(r#"{{"item":{card}}}"#))),
        ("direct hosted replay", replay(&format!(r#"hosted:{{"hosted_scope":{{}},"payload":{card}}}"#))),
        ("hosted replay", replay(&format!(r#"hosted:{{"hosted_scope":{{}},"payload":{{"item":{card}}}}}"#))),
        ("legacy direct hosted replay", replay(&format!(r#"{{"hosted_scope":{{}},"payload":{card}}}"#))),
        ("legacy hosted replay", replay(&format!(r#"{{"hosted_scope":{{}},"payload":{{"item":{card}}}}}"#))),
    ];
    for (name, sql) in cases {
        refuse(name, &sql)?;
    }
    migrator
        .batch_execute(&v15)
        .map_err(safe("make v15 fixture"))?;
    migrator
        .batch_execute(&step)
        .map_err(safe("downgrade after deletion"))?;
    let after = meta(&mut migrator, schema)?;
    assert_eq!(after["postgres_schema"], "14");
    assert_eq!(after["sqlite_schema"], "51");
    Ok(())
}

#[test]
fn trgm_verify_schema_rejects_missing_trgm_index() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!("DROP INDEX {schema}.items_title_trgm"))
        .map_err(safe("drop trgm index"))?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "verify_schema must detect a missing trgm index"
    );
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt),
        "open_runtime must detect a missing trgm index"
    );
    Ok(())
}

#[test]
fn trgm_verify_schema_rejects_wrong_collation_index() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let trgm_ns: String = migrator
        .query_one(
            "SELECT pg_catalog.quote_ident(n.nspname)::text \
             FROM pg_catalog.pg_extension e \
             JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = 'pg_trgm'",
            &[],
        )
        .map_err(safe("find pg_trgm namespace for collation test"))?
        .try_get(0)
        .map_err(safe("read pg_trgm namespace for collation test"))?;
    migrator
        .batch_execute(&format!(
            r#"DROP INDEX {schema}.items_title_trgm;
               CREATE INDEX items_title_trgm ON {schema}.items USING gin
               (title_fold COLLATE "default" {trgm_ns}.gin_trgm_ops)"#
        ))
        .map_err(safe("replace trgm index with wrong collation"))?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "verify_schema must detect a wrong collation on the trgm index"
    );
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt),
        "open_runtime must detect a wrong collation on the trgm index"
    );
    Ok(())
}

#[test]
fn trgm_verify_schema_detects_wrong_index_expression() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let trgm_ns: String = migrator
        .query_one(
            "SELECT pg_catalog.quote_ident(n.nspname)::text \
             FROM pg_catalog.pg_extension e \
             JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = 'pg_trgm'",
            &[],
        )
        .map_err(safe("find pg_trgm namespace"))?
        .try_get(0)
        .map_err(safe("read pg_trgm namespace"))?;
    migrator
        .batch_execute(&format!(
            r#"DROP INDEX {schema}.items_title_trgm;
               CREATE INDEX items_title_trgm ON {schema}.items USING gin
               (lower(description COLLATE "default") {trgm_ns}.gin_trgm_ops)"#
        ))
        .map_err(safe("replace the trgm index"))?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "verify_schema must detect a wrong trgm index expression"
    );
    Ok(())
}

#[test]
fn trgm_title_search_escapes_metacharacters_and_respects_member_scope() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let member = AgentId::new();
    let member_s = member.to_string();
    let bpct_id = board_core::BoardId::new().to_string();
    let bx_id = board_core::BoardId::new().to_string();
    let spct_id = board_core::StatusId::new().to_string();
    let sx_id = board_core::StatusId::new().to_string();
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    migrator
        .batch_execute(&insert_agent(schema, &member_s, "Member", 3))
        .map_err(safe("seed trgm member agent"))?;
    insert_board(&mut migrator, schema, &bpct_id, "pct-board").map_err(safe("insert pct board"))?;
    insert_board(&mut migrator, schema, &bx_id, "x-board").map_err(safe("insert x board"))?;
    for (sid, bid) in [(&spct_id, &bpct_id), (&sx_id, &bx_id)] {
        migrator
            .execute(
                &format!(
                    "INSERT INTO {schema}.statuses \
                     (id,board_id,kind,name,category,position,data) \
                     VALUES ($1,$2,'task','Open','active',1,'{{}}')"
                ),
                &[sid, bid],
            )
            .map_err(safe("insert trgm status"))?;
    }
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.board_members \
                 (board_id,agent_id,joined_at) VALUES ($1,$2,1)"
            ),
            &[&bpct_id, &member_s],
        )
        .map_err(safe("insert trgm board member"))?;
    let items: &[(&str, &str, u64, &str)] = &[
        (&bpct_id, &spct_id, 1, "100% done"),
        (&bpct_id, &spct_id, 2, "some_thing"),
        (&bpct_id, &spct_id, 3, "foo\\bar"),
        (&bpct_id, &spct_id, 4, "foobar"),
        (&bx_id, &sx_id, 1, "100x done"),
        (&bx_id, &sx_id, 2, "100% saved"),
    ];
    let insert_sql = format!(
        "INSERT INTO {schema}.items \
         (id,board_id,kind,status_id,number,title,title_fold,description, \
          priority,rank,version,comment_count,created_by,created_by_name, \
          created_at,updated_at,status_changed_at,card,data) \
         VALUES ($1,$2,'task',$3,$4,$5,$6,'',0,'a0',1,0,$7,'Member', \
                 1,1,1,$8,$9)"
    );
    for (bid, sid, number, title) in items {
        let tid = board_core::TaskId::new();
        let iid = tid.to_string();
        let card = serde_json::to_string(&board_core::ItemCard {
            appearance: board_core::appearance::ProjectAppearance::default(),
            id: board_core::ItemId::Task(tid),
            board_id: bid.parse()?,
            kind: board_core::ItemKind::Task,
            duplicate_of: None,
            number: *number,
            key: None,
            title: board_core::ItemTitle::parse(title)?,
            status_id: sid.parse()?,
            waiting_on: None,
            waiting_by: None,
            waiting_question: None,
            waiting_questions: None,
            wait_id: None,
            waiting_since: None,
            waits: Vec::new(),
            status_category: None,
            rank: board_core::Rank::parse("a0")?,
            owner: None,
            subscriber_ids: Vec::new(),
            subscriber_count: 0,
            attachment_count: 0,
            priority: board_core::Priority::None,
            estimate: None,
            due: None,
            labels: Vec::new(),
            pull_requests: Vec::new(),
            fields: std::collections::BTreeMap::new(),
            project_id: None,
            milestone: None,
            parent_id: None,
            version: 1,
            comment_count: 0,
            child_count: Some(0),
            open_child_count: Some(0),
            open_deps: None,
            dep_count: None,
            task_count: None,
            open_task_count: None,
            created_by: board_core::AgentRef {
                id: member,
                name: board_core::AgentName::parse("Member")?,
                presence: None,
            },
            created_at: board_core::Timestamp(1),
            updated_at: board_core::Timestamp(1),
            status_changed_at: board_core::Timestamp(1),
            claimed_at: None,
            owner_active_at: None,
            owner_assigned_at: None,
            completed_at: None,
            deleted: false,
        })?;
        let number_i64 = i64::try_from(*number)?;
        let fold = title.to_lowercase();
        migrator
            .execute(
                &insert_sql,
                &[
                    &iid,
                    bid,
                    sid,
                    &number_i64,
                    title,
                    &fold,
                    &member_s,
                    &card,
                    &card,
                ],
            )
            .map_err(safe("insert trgm item"))?;
    }

    // (b) EXPLAIN shows the GIN index when seqscan is disabled.
    let plan = {
        let mut tx = migrator.transaction().map_err(safe("start EXPLAIN tx"))?;
        tx.batch_execute("SET LOCAL enable_seqscan = off")
            .map_err(safe("disable seqscan"))?;
        let abc_pat = String::from("%abc%");
        let rows = tx
            .query(
                &format!(
                    r"EXPLAIN (FORMAT TEXT)
                       SELECT i.id FROM {schema}.items i
                       WHERE i.title_fold LIKE $1 ESCAPE E'\\'"
                ),
                &[&abc_pat],
            )
            .map_err(safe("run EXPLAIN on trgm LIKE"))?;
        let text = rows
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        tx.rollback().map_err(safe("rollback EXPLAIN tx"))?;
        text
    };
    assert!(
        plan.contains("items_title_trgm"),
        "EXPLAIN must reference items_title_trgm, got:\n{plan}"
    );

    // (a) escape check and (c) member scope via Store.
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let pct_query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
        title: Some(board_core::TitleQuery::parse("%")?),
        ..board_store::ItemSearch::default()
    });
    let found_pct =
        rt.block_on(store.find_items(pct_query.clone(), board_core::PageRequest::first()))?;
    let pct_titles: Vec<&str> = found_pct.items.iter().map(|c| c.title.as_str()).collect();
    assert!(
        pct_titles.contains(&"100% done"),
        "find_items for % must include 100% done"
    );
    assert!(
        pct_titles.contains(&"100% saved"),
        "find_items for % must include 100% saved"
    );
    assert!(
        !pct_titles.contains(&"100x done"),
        "find_items for % must not include 100x done"
    );
    let under_query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
        title: Some(board_core::TitleQuery::parse("_")?),
        ..board_store::ItemSearch::default()
    });
    let found_under =
        rt.block_on(store.find_items(under_query, board_core::PageRequest::first()))?;
    let under_titles: Vec<&str> = found_under.items.iter().map(|c| c.title.as_str()).collect();
    assert!(
        under_titles.contains(&"some_thing"),
        "find_items for _ must include some_thing"
    );
    assert!(
        !under_titles.contains(&"100x done"),
        "find_items for _ must not include 100x done"
    );
    let found_member = rt.block_on(store.find_items_for_member(
        pct_query,
        board_core::PageRequest::first(),
        member,
    ))?;
    let member_titles: Vec<&str> = found_member
        .items
        .iter()
        .map(|c| c.title.as_str())
        .collect();
    assert_eq!(
        member_titles,
        ["100% done"],
        "member-scoped find must hide ungranted boards"
    );

    // (d) query_items: SQL LIKE escaping and board scope.
    let make_contains = |text: &str| -> board_store::FilterQuery {
        use board_core::filter::{
            Direction, FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition,
            ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        board_store::FilterQuery {
            boards: vec![],
            kind: board_core::ItemKind::Task,
            filter: ResolvedFilter {
                all: vec![ResolvedTerm::Condition(ResolvedCondition {
                    field: FilterField::Title,
                    key: None,
                    op: FilterOp::Contains,
                    values: ResolvedValues::Text(vec![text.to_string()]),
                    class: PredicateClass::Server,
                })],
            },
            order: QueryOrder::Created(Direction::Asc),
            now: board_core::Timestamp(0),
        }
    };

    let qi_pct =
        rt.block_on(store.query_items(make_contains("%"), board_core::PageRequest::first()))?;
    let qi_pct_titles: Vec<&str> = qi_pct.items.iter().map(|c| c.title.as_str()).collect();
    assert!(
        qi_pct_titles.contains(&"100% done"),
        "query_items for % must include 100% done"
    );
    assert!(
        qi_pct_titles.contains(&"100% saved"),
        "query_items for % must include 100% saved"
    );
    assert!(
        !qi_pct_titles.contains(&"100x done"),
        "query_items for % must not include 100x done"
    );

    let qi_under =
        rt.block_on(store.query_items(make_contains("_"), board_core::PageRequest::first()))?;
    let qi_under_titles: Vec<&str> = qi_under.items.iter().map(|c| c.title.as_str()).collect();
    assert!(
        qi_under_titles.contains(&"some_thing"),
        "query_items for _ must include some_thing"
    );
    assert!(
        !qi_under_titles.contains(&"100x done"),
        "query_items for _ must not include 100x done"
    );

    let qi_bs =
        rt.block_on(store.query_items(make_contains("\\"), board_core::PageRequest::first()))?;
    let qi_bs_titles: Vec<&str> = qi_bs.items.iter().map(|c| c.title.as_str()).collect();
    assert!(
        qi_bs_titles.contains(&"foo\\bar"),
        "query_items for \\ must include foo\\bar"
    );
    assert!(
        !qi_bs_titles.contains(&"foobar"),
        "query_items for \\ must not include foobar"
    );

    // Paged query_items for %: limit=1 walks matching rows only (no wildcard leak).
    {
        let page1 = rt.block_on(store.query_items(
            make_contains("%"),
            board_core::PageRequest {
                limit: 1,
                after: None,
            },
        ))?;
        assert_eq!(page1.items.len(), 1, "page1 must return 1 item");
        assert!(page1.next.is_some(), "page1 must return a next token");
        let page2 = rt.block_on(store.query_items(
            make_contains("%"),
            board_core::PageRequest {
                limit: 1,
                after: page1.next,
            },
        ))?;
        let mut all_paged: Vec<&str> = page1
            .items
            .iter()
            .chain(page2.items.iter())
            .map(|c| c.title.as_str())
            .collect();
        all_paged.sort_unstable();
        assert_eq!(
            all_paged,
            ["100% done", "100% saved"],
            "paged query_items for % must return only literal % titles"
        );
        assert!(page2.next.is_none(), "page2 must be terminal");
    }

    // Member-scoped query_items_in_scope hides ungranted boards.
    {
        let q = make_contains("%");
        let qi_member = rt.block_on(store.query_items_in_scope(
            board_store::CatalogQuery {
                boards: None,
                member: Some(member),
                statuses: false,
                labels: false,
                item_names: std::collections::BTreeSet::new(),
            },
            Box::new(move |_| Ok(q)),
            board_core::PageRequest::first(),
        ))?;
        let qi_member_titles: Vec<&str> =
            qi_member.items.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            qi_member_titles,
            ["100% done"],
            "member-scoped query_items must exclude ungranted boards"
        );
    }

    // Board-scoped query_items hides the other board.
    let bpct_bid: board_core::BoardId = bpct_id.parse()?;
    {
        use board_core::filter::{
            Direction, FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition,
            ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        let qi_scoped = rt.block_on(store.query_items(
            board_store::FilterQuery {
                boards: vec![bpct_bid],
                kind: board_core::ItemKind::Task,
                filter: ResolvedFilter {
                    all: vec![ResolvedTerm::Condition(ResolvedCondition {
                        field: FilterField::Title,
                        key: None,
                        op: FilterOp::Contains,
                        values: ResolvedValues::Text(vec!["%".to_string()]),
                        class: PredicateClass::Server,
                    })],
                },
                order: QueryOrder::Created(Direction::Asc),
                now: board_core::Timestamp(0),
            },
            board_core::PageRequest::first(),
        ))?;
        let qi_scoped_titles: Vec<&str> =
            qi_scoped.items.iter().map(|c| c.title.as_str()).collect();
        assert!(
            qi_scoped_titles.contains(&"100% done"),
            "board-scoped query_items must find 100% done"
        );
        assert!(
            !qi_scoped_titles.contains(&"100% saved"),
            "board-scoped query_items must hide x-board 100% saved"
        );
    }

    // Unsupported title op returns Invalid.
    {
        use board_core::filter::{
            Direction, FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition,
            ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        let result = rt.block_on(store.query_items(
            board_store::FilterQuery {
                boards: vec![],
                kind: board_core::ItemKind::Task,
                filter: ResolvedFilter {
                    all: vec![ResolvedTerm::Condition(ResolvedCondition {
                        field: FilterField::Title,
                        key: None,
                        op: FilterOp::IsNot,
                        values: ResolvedValues::Text(vec!["%".to_string()]),
                        class: PredicateClass::Server,
                    })],
                },
                order: QueryOrder::Created(Direction::Asc),
                now: board_core::Timestamp(0),
            },
            board_core::PageRequest::first(),
        ));
        assert!(
            matches!(result, Err(board_store::StoreError::Invalid(_))),
            "unsupported title op must return Invalid"
        );
    }

    // OR group: title:% OR title:\ matches both metacharacter titles.
    {
        use board_core::filter::{
            Direction, FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition,
            ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        let qi_or = rt.block_on(store.query_items(
            board_store::FilterQuery {
                boards: vec![],
                kind: board_core::ItemKind::Task,
                filter: ResolvedFilter {
                    all: vec![ResolvedTerm::Any {
                        any: vec![
                            ResolvedCondition {
                                field: FilterField::Title,
                                key: None,
                                op: FilterOp::Contains,
                                values: ResolvedValues::Text(vec!["%".to_string()]),
                                class: PredicateClass::Server,
                            },
                            ResolvedCondition {
                                field: FilterField::Title,
                                key: None,
                                op: FilterOp::Contains,
                                values: ResolvedValues::Text(vec!["\\".to_string()]),
                                class: PredicateClass::Server,
                            },
                        ],
                    }],
                },
                order: QueryOrder::Created(Direction::Asc),
                now: board_core::Timestamp(0),
            },
            board_core::PageRequest::first(),
        ))?;
        let qi_or_titles: Vec<&str> = qi_or.items.iter().map(|c| c.title.as_str()).collect();
        assert!(
            qi_or_titles.contains(&"100% done"),
            "OR-group must include 100% done"
        );
        assert!(
            qi_or_titles.contains(&"foo\\bar"),
            "OR-group must include foo\\bar"
        );
        assert!(
            !qi_or_titles.contains(&"100x done"),
            "OR-group must exclude 100x done"
        );
        assert!(
            !qi_or_titles.contains(&"foobar"),
            "OR-group must exclude foobar"
        );
    }

    Ok(())
}

#[test]
fn title_fold_query_items_unicode_title_search() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let admin = board_store::WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        idempotency: None,
        now: board_core::Timestamp(10),
        surface: None,
        client_session: None,
    };
    let token_digest = board_core::TokenDigest::new([7; 32]);
    let agent = board_core::AgentRef::from(
        &rt.block_on(store.register_agent(
            &admin,
            serde_json::from_value(serde_json::json!({
                "name": "unimember",
                "kind": "agent"
            }))?,
            token_digest,
        ))?
        .value,
    );
    let ctx = board_store::WriteCtx {
        actor: board_core::ActorRef::Agent {
            agent,
            token_digest,
        },
        ..admin
    };
    let board = rt
        .block_on(store.create_board(
            &ctx,
            serde_json::from_value(serde_json::json!({
                "slug": "uni-board",
                "name": "Uni Board"
            }))?,
        ))?
        .value
        .board
        .id;

    let mut created_ids = Vec::new();
    for title in ["Render \u{00c9}lan", "\u{00dc}ber fast", "ascii only"] {
        let item = rt.block_on(store.create_item(
            &ctx,
            serde_json::from_value(serde_json::json!({
                "board": board,
                "kind": "task",
                "title": title,
                "creator_level": "none"
            }))?,
            None,
        ))?;
        created_ids.push(item.value.item.id);
    }
    // Verify UPDATE path refreshes title_fold as well.
    let updated = rt.block_on(store.update_item(
        &ctx,
        created_ids[2],
        serde_json::from_value(serde_json::json!({
            "title": "ops \u{00fc}bersicht"
        }))?,
        board_core::Precondition::default(),
    ))?;
    assert_eq!(updated.value.item.title.as_str(), "ops \u{00fc}bersicht");

    let make_contains = |text: &str| -> board_store::FilterQuery {
        use board_core::filter::{
            Direction, FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition,
            ResolvedFilter, ResolvedTerm, ResolvedValues,
        };
        board_store::FilterQuery {
            boards: vec![],
            kind: board_core::ItemKind::Task,
            filter: ResolvedFilter {
                all: vec![ResolvedTerm::Condition(ResolvedCondition {
                    field: FilterField::Title,
                    key: None,
                    op: FilterOp::Contains,
                    values: ResolvedValues::Text(vec![text.to_string()]),
                    class: PredicateClass::Server,
                })],
            },
            order: QueryOrder::Created(Direction::Asc),
            now: board_core::Timestamp(0),
        }
    };

    // Cross-case lowercase query finds uppercase E-acute title.
    let found_e = rt.block_on(store.query_items(
        make_contains("\u{00e9}lan"),
        board_core::PageRequest::first(),
    ))?;
    let titles_e: Vec<&str> = found_e.items.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles_e, vec!["Render \u{00c9}lan"]);

    // Cross-case lowercase query finds uppercase U-umlaut title.
    let found_u = rt.block_on(store.query_items(
        make_contains("\u{00fc}ber"),
        board_core::PageRequest::first(),
    ))?;
    let titles_u: Vec<&str> = found_u.items.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles_u, vec!["\u{00dc}ber fast", "ops \u{00fc}bersicht"]);

    // Cross-case uppercase query finds updated lowercase U-umlaut title.
    let found_upper = rt.block_on(store.query_items(
        make_contains("\u{00dc}BERSICHT"),
        board_core::PageRequest::first(),
    ))?;
    let titles_upper: Vec<&str> = found_upper.items.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles_upper, vec!["ops \u{00fc}bersicht"]);

    // Title ordering follows SQLite NOCASE (ASCII-only lower(title COLLATE "C"))
    // and paginates deterministically with keyset tokens.
    let title_order_query = board_store::FilterQuery {
        boards: vec![board],
        kind: board_core::ItemKind::Task,
        filter: board_core::filter::ResolvedFilter { all: vec![] },
        order: board_core::filter::QueryOrder::Title(board_core::filter::Direction::Asc),
        now: board_core::Timestamp(0),
    };
    let page1 = rt.block_on(store.query_items(
        title_order_query.clone(),
        board_core::PageRequest {
            limit: 2,
            after: None,
        },
    ))?;
    let p1_titles: Vec<&str> = page1.items.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(
        p1_titles,
        vec!["ops \u{00fc}bersicht", "Render \u{00c9}lan"]
    );
    assert!(page1.next.is_some(), "expected second page for title order");
    let page2 = rt.block_on(store.query_items(
        title_order_query,
        board_core::PageRequest {
            limit: 2,
            after: page1.next,
        },
    ))?;
    let p2_titles: Vec<&str> = page2.items.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(p2_titles, vec!["\u{00dc}ber fast"]);
    assert!(page2.next.is_none());

    Ok(())
}

fn check_private_head(version: i64) -> TestResult {
    let workspace = if version >= 12 {
        title_fold_workspace(version)?
    } else {
        predecessor_workspace(version)?
    };
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    let recipient = AgentId::new();
    let recipient_text = recipient.to_string();
    let agent: board_core::Agent = serde_json::from_value(serde_json::json!({
        "id": recipient, "name": "reader", "kind": "agent", "created_at": 1
    }))?;
    migrator
        .batch_execute(&insert_agent(schema, &recipient_text, "reader", 2))
        .map_err(safe("seed the inbox agent"))?;
    let event = InboxEvent {
        recipient,
        seq: Seq(1),
        tag: EventTag(9),
        at: Timestamp(10),
        redacted: false,
        body: InboxEventBody::MessagesRead {
            ids: vec![MessageId::new()],
        },
    };
    let data = serde_json::to_string(&event)?;
    migrator
        .execute(
            &format!("UPDATE {schema}.agents SET data=$2,inbox_seq=1,inbox_tag=9 WHERE id=$1"),
            &[&recipient_text, &serde_json::to_string(&agent)?],
        )
        .map_err(safe("seed private head"))?;
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.inbox_events (recipient,seq,tag,at,kind,data)
                 VALUES ($1,1,9,10,$2,$3)"
            ),
            &[&recipient_text, &event.body.kind(), &data],
        )
        .map_err(safe("seed private event"))?;
    let mut expected = meta(&mut migrator, schema)?;
    expected.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());
    migrate(&workspace.migrator_config(), NoTls, schema)?;
    assert_eq!(meta(&mut migrator, schema)?, expected);
    assert_eq!(tables(&mut migrator, schema)?, PORTED);
    workspace.grant_store_access()?;
    let store = conformance_store(&workspace.runtime_config(), schema, None)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let lookup = board_core::AgentLookup::Id(recipient);
    assert_eq!(runtime.block_on(store.get_agent(&lookup))?, agent);
    let start = Cursor::start(store.store_id());
    let events = runtime.block_on(store.inbox_after(recipient, &start, 10))?;
    assert_eq!(events, [std::sync::Arc::new(event)]);
    assert_eq!(
        runtime.block_on(store.inbox_head(recipient))?,
        Cursor {
            store_id: store.store_id(),
            seq: Seq(1),
            tag: EventTag(9),
        },
        "private head must survive the upgrade from version {version}"
    );
    let preserved: bool = migrator
        .query_one(
            &format!("SELECT NOT EXISTS (SELECT 1 FROM {schema}.favorites)"),
            &[],
        )
        .map_err(safe("check favorites table"))?
        .try_get(0)
        .map_err(safe("read favorites table check"))?;
    assert!(preserved);
    Ok(())
}

#[test]
fn a_version_five_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = version_five_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.events (seq, tag, at, actor, actor_name, kind, data)
                 VALUES (12, 13, 14, 'agent_a', 'Alice', 'board_created', '{{}}');"
        ))
        .map_err(safe("seed the version 5 event"))?;
    let snapshot = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query_one(
                &format!(
                    "SELECT ARRAY[(SELECT to_jsonb(b)::text FROM {schema}.boards b),
                                   (SELECT to_jsonb(a)::text FROM {schema}.agents a),
                                   (SELECT (to_jsonb(e) - 'client_session')::text FROM {schema}.events e)]"
                ),
                &[],
            )
            .map_err(safe("query the version 5 rows"))?
            .try_get(0)
            .map_err(safe("read the version 5 rows"))
    };
    let before = snapshot(&mut migrator)?;
    let mut expected_meta = meta(&mut migrator, schema)?;
    expected_meta.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected_meta.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());
    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert!(
            meta(&mut migrator, schema)? == expected_meta,
            "expected only the schema versions to change"
        );
        assert!(
            snapshot(&mut migrator)? == before,
            "migration changed version 5 data"
        );
        let session_null: bool = migrator
            .query_one(
                &format!("SELECT client_session IS NULL FROM {schema}.events WHERE seq = 12"),
                &[],
            )
            .map_err(safe("query client_session after v5 upgrade"))?
            .try_get(0)
            .map_err(safe("read client_session after v5 upgrade"))?;
        assert!(session_null, "existing event client_session must be NULL");
    }
    migrator
        .batch_execute(&format!(
            "INSERT INTO {schema}.events (seq, tag, at, actor, actor_name, client_session, kind, data)
                 VALUES (13, 14, 15, 'agent_a', 'Alice', 'ses_pg_v6', 'board_updated', '{{}}');"
        ))
        .map_err(safe("insert event with client_session"))?;
    let recorded: Option<String> = migrator
        .query_one(
            &format!("SELECT client_session FROM {schema}.events WHERE seq = 13"),
            &[],
        )
        .map_err(safe("query recorded client_session"))?
        .try_get(0)
        .map_err(safe("read recorded client_session"))?;
    assert_eq!(recorded.as_deref(), Some("ses_pg_v6"));
    Ok(())
}

#[test]
fn version_four_board_write_finishes_before_upgrade_takes_ddl_locks() -> TestResult {
    let workspace = version_four_workspace()?;
    let schema = &workspace.schema;
    let mut holder = workspace.migrator()?;
    seed_slug_owner(&mut holder, schema)?;
    holder
        .batch_execute(&format!(
            "INSERT INTO {schema}.settings VALUES ('postgres_write_lock', '')"
        ))
        .map_err(safe("seed the version 4 write lock"))?;
    let holder_pid = backend_pid(&mut holder)?;
    let mut writer = holder
        .transaction()
        .map_err(safe("start the version 4 writer"))?;
    writer
        .batch_execute(&format!(
            "SET LOCAL lock_timeout = '3s';
             SELECT 1 FROM {schema}.settings WHERE key = 'postgres_write_lock' FOR UPDATE"
        ))
        .map_err(safe("acquire the version 4 writer lock"))?;
    let mut config = workspace.migrator_config();
    config.application_name(schema);
    let mut observer = workspace.admin()?;
    thread::scope(|scope| -> TestResult {
        let moving = scope.spawn(move || migrate(&config, NoTls, schema));
        let deadline = Instant::now() + Duration::from_secs(3);
        let waited = loop {
            let blocked: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1
                                    AND $2 = ANY(pg_blocking_pids(pid)))",
                    &[&schema, &holder_pid],
                )
                .map_err(safe("check the migration wait for the version 4 writer"))?
                .try_get(0)
                .map_err(safe("read the migration wait"))?;
            if blocked || moving.is_finished() || Instant::now() >= deadline {
                break blocked;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let board = insert_board(&mut writer, schema, "during_upgrade", "During-Upgrade")
            .map_err(safe("insert a board while the migration waits"));
        if board.is_ok() {
            writer
                .commit()
                .map_err(safe("commit the version 4 board write"))?;
        } else {
            writer
                .rollback()
                .map_err(safe("release the version 4 writer lock"))?;
        }
        let upgrade = moving
            .join()
            .map_err(|_| "the upgrade connection stopped")?;
        assert!(waited, "migration did not wait for the version 4 writer");
        assert!(
            board.is_ok() && upgrade.is_ok(),
            "writer {board:?}, upgrade {upgrade:?}"
        );
        Ok(())
    })?;
    let board_exists: bool = observer
        .query_one(
            &format!("SELECT EXISTS (SELECT 1 FROM {schema}.boards WHERE id = 'during_upgrade')"),
            &[],
        )
        .map_err(safe("find the board after version 5 upgrade"))?
        .try_get(0)
        .map_err(safe("read the board check after version 5 upgrade"))?;
    assert!(
        board_exists,
        "migration preserved the version 4 writer's board"
    );
    Ok(())
}

#[test]
fn wiki_paths_accept_long_values_and_reserve_exact_names() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    seed_slug_owner(&mut workspace.migrator()?, schema)?;
    let mut runtime = workspace.runtime()?;
    let raw: String = runtime
        .query_one(
            "SELECT string_agg(md5(n::text), '' ORDER BY n) FROM generate_series(1, 188) n",
            &[],
        )
        .map_err(safe("generate the long wiki path"))?
        .try_get(0)
        .map_err(safe("read the long wiki path"))?;
    let prefix = &raw[..5_999];
    let early = WikiPath::parse(&format!("{prefix}A"))?;
    let late = WikiPath::parse(&format!("{prefix}a"))?;
    let insert = format!(
        "INSERT INTO {schema}.wiki_pages (id, board_id, path, revision, markdown)
         VALUES ($1, 'board_a', $2, 1, '')"
    );
    for (id, path) in [("late", &late), ("early", &early)] {
        runtime
            .execute(&insert, &[&id, &path.as_str()])
            .map_err(safe("insert a 6000-byte wiki path"))?;
    }
    assert_eq!(
        sqlstate(runtime.execute(&insert, &[&"duplicate", &early.as_str()])).as_deref(),
        Some(UNIQUE_VIOLATION),
    );
    assert_eq!(
        sqlstate(runtime.execute(
            &format!("UPDATE {schema}.wiki_pages SET path = $1 WHERE id = 'late'"),
            &[&early.as_str()],
        ))
        .as_deref(),
        Some(UNIQUE_VIOLATION),
    );
    let ordered: Vec<String> = runtime
        .query_one(&format!(
            "SELECT ARRAY(SELECT path FROM {schema}.wiki_pages WHERE board_id = 'board_a' ORDER BY path)"
        ), &[])
        .map_err(safe("check bytewise wiki path order"))?
        .try_get(0)
        .map_err(safe("read the ordered wiki paths"))?;
    assert_eq!(ordered, [early.as_str(), late.as_str()]);
    Ok(())
}

#[test]
fn wiki_path_reservations_serialize_concurrent_inserts() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    seed_slug_owner(&mut workspace.migrator()?, schema)?;
    let mut holder = workspace.runtime()?;
    let mut observer = workspace.admin()?;
    let holder_pid = backend_pid(&mut holder)?;
    let insert = format!("INSERT INTO {schema}.wiki_pages VALUES ($1, 'board_a', $2, 1, '')");
    for (path, isolation, conflict) in [
        (
            "current.md",
            IsolationLevel::ReadCommitted,
            UNIQUE_VIOLATION,
        ),
        (
            "snapshot.md",
            IsolationLevel::RepeatableRead,
            SERIALIZATION_FAILURE,
        ),
    ] {
        let mut waiter = workspace.runtime()?;
        let waiter_pid = backend_pid(&mut waiter)?;
        let mut guard = holder
            .transaction()
            .map_err(safe("start the wiki path holder"))?;
        guard
            .execute(&insert, &[&path, &path])
            .map_err(safe("reserve the wiki path"))?;
        thread::scope(|scope| -> TestResult {
            let pending = scope.spawn(|| -> Result<_, String> {
                let mut claim = waiter
                    .build_transaction()
                    .isolation_level(isolation)
                    .start()
                    .map_err(safe("start the wiki path waiter"))?;
                claim
                    .batch_execute(&format!(
                        "SET LOCAL statement_timeout = '8s'; SELECT id FROM {schema}.wiki_pages"
                    ))
                    .map_err(safe("establish the wiki path waiter's snapshot"))?;
                Ok(sqlstate(claim.execute(&insert, &[&"other", &path])))
            });
            let waited = waits_on_connection(&mut observer, holder_pid, waiter_pid, || {
                pending.is_finished()
            })?;
            guard
                .commit()
                .map_err(safe("commit the wiki path holder"))?;
            let result = pending
                .join()
                .map_err(|_| "the wiki path waiter stopped")??;
            assert!(
                waited,
                "duplicate wiki path did not wait for the first insert"
            );
            assert_eq!(result.as_deref(), Some(conflict));
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn wiki_markdown_bytes_survive_revision_retention() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    seed_slug_owner(&mut workspace.migrator()?, schema)?;
    let mut runtime = workspace.runtime()?;
    let retained = "retained \0 café";
    let current = "current \0 東京";
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.wiki_pages VALUES ('page', 'board_a', 'Guide', 1, 'first')"
        ))
        .map_err(safe("insert the first wiki revision"))?;
    for (revision, text) in [(2_i64, retained), (3, current)] {
        let mut edit = runtime.transaction().map_err(safe("start the wiki edit"))?;
        edit.batch_execute(&format!(
            "INSERT INTO {schema}.wiki_revisions
             SELECT id, revision, markdown FROM {schema}.wiki_pages WHERE id = 'page'"
        ))
        .map_err(safe("retain the old wiki Markdown"))?;
        edit.execute(&format!(
            "UPDATE {schema}.wiki_pages SET revision = $1, markdown = $2::bytea WHERE id = 'page'"
        ), &[&revision, &text.as_bytes()]).map_err(safe("write wiki Markdown bytes"))?;
        edit.execute(
            &format!(
                "DELETE FROM {schema}.wiki_revisions WHERE page_id = 'page' AND revision < $1"
            ),
            &[&(revision - 1)],
        )
        .map_err(safe("prune earlier wiki revisions"))?;
        edit.commit()
            .map_err(safe("commit wiki revision retention"))?;
    }
    let row = runtime
        .query_one(
            &format!(
                "SELECT page.markdown, old.markdown, old.revision FROM {schema}.wiki_pages AS page
         JOIN {schema}.wiki_revisions AS old ON page.id = old.page_id"
            ),
            &[],
        )
        .map_err(safe("read the current and retained Markdown"))?;
    let current_bytes: Vec<u8> = row
        .try_get(0)
        .map_err(safe("decode current Markdown bytes"))?;
    let retained_bytes: Vec<u8> = row
        .try_get(1)
        .map_err(safe("decode retained Markdown bytes"))?;
    let retained_revision: i64 = row
        .try_get(2)
        .map_err(safe("read the retained revision number"))?;
    assert_eq!(retained_revision, 2);
    assert_eq!(String::from_utf8(current_bytes)?, current);
    assert_eq!(String::from_utf8(retained_bytes)?, retained);
    Ok(())
}

fn seed_v5_items(client: &mut Client, schema: &str) -> Result<(), String> {
    seed_slug_owner(client, schema)?;
    client
        .batch_execute(&format!(
            "INSERT INTO {schema}.statuses (id, board_id, kind, name, category, position, data)
             VALUES ('status_a', 'board_a', 'task', 'Open', 'active', 1, '{{}}');
         INSERT INTO {schema}.items
             (id, board_id, kind, status_id, number, key, title, title_fold, description, priority,
              rank, version, comment_count, created_by, created_by_name, created_at, updated_at,
              status_changed_at, card, data)
         SELECT id, 'board_a', 'task', 'status_a', number, key, title, title_fold, '', 0, 'a',
                1, 0, 'agent_a', 'Alice', 1, 1, 1, '{{}}', '{{}}'
         FROM (VALUES ('a', 1, 'KEY', 'zulu', 'zulu'), ('b', 2, 'key', 'Alpha', 'alpha'),
                      ('c', 3, NULL, 'alpha', 'alpha'), ('d', 4, NULL, 'Éclair', 'éclair'),
                      ('e', 5, NULL, 'éclair', 'éclair')) AS seed(id, number, key, title, title_fold)"
        ))
        .map_err(safe("seed the version 5 item graph"))
}

#[test]
fn item_keys_and_aliases_share_a_reservation_under_concurrent_writes() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let (mut runtime, mut waiter, mut observer) = (
        workspace.runtime()?,
        workspace.runtime()?,
        workspace.admin()?,
    );
    seed_v5_items(&mut workspace.migrator()?, schema)?;
    let (holder_pid, waiter_pid) = (backend_pid(&mut runtime)?, backend_pid(&mut waiter)?);
    let mut guard = runtime
        .transaction()
        .map_err(safe("start the item key holder"))?;
    guard
        .batch_execute(&format!(
            "INSERT INTO {schema}.item_key_aliases VALUES ('board_a', 'MOVED', 'a')"
        ))
        .map_err(safe("reserve an item key"))?;
    thread::scope(|scope| -> TestResult {
        let pending = scope.spawn(move || -> Result<_, String> {
            waiter
                .batch_execute("SET statement_timeout = '8s'")
                .map_err(safe("limit the item key wait"))?;
            Ok(sqlstate(waiter.batch_execute(&format!(
                "UPDATE {schema}.items SET key = 'MOVED' WHERE id = 'b'"
            ))))
        });
        let waited = waits_on_connection(&mut observer, holder_pid, waiter_pid, || {
            pending.is_finished()
        })?;
        guard.commit().map_err(safe("commit the item key alias"))?;
        assert!(waited, "live key write did not wait for the alias");
        assert_eq!(
            pending
                .join()
                .map_err(|_| "the live key waiter stopped")??
                .as_deref(),
            Some(UNIQUE_VIOLATION),
        );
        Ok(())
    })
}

#[test]
fn version_five_enforces_the_item_graph_and_blob_fences() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut runtime = workspace.runtime()?;
    seed_v5_items(&mut workspace.migrator()?, schema)?;
    let key = format!("sha256/{}", "a".repeat(64));
    let sql = |statement: &str| statement.replace("{schema}", schema).replace("{key}", &key);
    let order: Vec<String> = runtime
        .query_one(
            &sql(
                "SELECT ARRAY(SELECT id FROM {schema}.items WHERE kind = 'task'
                           ORDER BY pg_catalog.lower(title COLLATE pg_catalog.\"C\"), id)",
            ),
            &[],
        )
        .map_err(safe("check SQLite ASCII title order"))?
        .try_get(0)
        .map_err(safe("read the item title order"))?;
    assert_eq!(order, ["b", "c", "a", "d", "e"]);

    runtime.batch_execute(&sql(
        "INSERT INTO {schema}.item_key_aliases VALUES ('board_a', 'KEY', 'a');
         UPDATE {schema}.items SET due = '2000-02-29' WHERE id = 'a';
         INSERT INTO {schema}.comments (id, item_id, created_at, author, author_name, data)
             VALUES ('root', 'a', 1, 'agent_a', 'Alice', '{\"body\":\"keep\"}');
         INSERT INTO {schema}.comments (id, item_id, created_at, author, author_name, data, reply_to)
             VALUES ('reply', 'a', 2, 'agent_a', 'Alice', '{}', 'root');
         UPDATE {schema}.comments SET resolved_by_comment = 'reply',
             data = '{\"body\":\"keep\",\"resolved_by_comment\":\"reply\"}' WHERE id = 'root';
         INSERT INTO {schema}.comment_revisions VALUES ('reply', 1, 'old', '[]', 'agent_a', 2);
         INSERT INTO {schema}.comment_reactions VALUES ('a', NULL, 'agent_a', 'eyes', 1);
         INSERT INTO {schema}.blob_states VALUES ('{key}', 18446744073709551615);
         INSERT INTO {schema}.attachments
             VALUES ('file', 'board_a', 'a', 'reply', '{key}', 'a.txt', 1, 'text/plain',
                     pg_catalog.repeat('a', 64), 'agent_a', 'Alice', 1);
         INSERT INTO {schema}.blob_erasures VALUES ('{key}', 1, 7);
         INSERT INTO {schema}.blob_erasure_sources VALUES ('{key}', 'reply');
         INSERT INTO {schema}.wiki_pages VALUES ('page_a', 'board_a', 'Guide', 1, '');
         INSERT INTO {schema}.wiki_pages VALUES ('page_b', 'board_a', 'guide', 1, '');
         INSERT INTO {schema}.wiki_revisions VALUES ('page_a', 1, 'old');"
    )).map_err(safe("populate the new schema as runtime"))?;

    for (statement, expected) in [
        (
            "INSERT INTO {schema}.item_key_aliases VALUES ('board_a', 'key', 'a')",
            UNIQUE_VIOLATION,
        ),
        (
            "UPDATE {schema}.items SET key = 'KEY' WHERE id = 'b'",
            UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO {schema}.comment_reactions VALUES ('a', NULL, 'agent_a', 'eyes', 1)",
            UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO {schema}.blob_states VALUES ('{key}', 1)",
            UNIQUE_VIOLATION,
        ),
        (
            "INSERT INTO {schema}.blob_states VALUES ('sha256/wrong', 1)",
            "SQLSTATE 23514",
        ),
        (
            "UPDATE {schema}.blob_states SET generation = 0 WHERE key = '{key}'",
            "SQLSTATE 23514",
        ),
        (
            "UPDATE {schema}.blob_states SET generation = 18446744073709551616 WHERE key = '{key}'",
            "SQLSTATE 23514",
        ),
        (
            "UPDATE {schema}.blob_erasures SET generation = 1.5 WHERE key = '{key}'",
            "SQLSTATE 23514",
        ),
        (
            "UPDATE {schema}.items SET due = '2100-02-29' WHERE id = 'a'",
            "SQLSTATE 23514",
        ),
        (
            "UPDATE {schema}.items SET estimate = 65 WHERE id = 'a'",
            "SQLSTATE 23514",
        ),
        (
            "DELETE FROM {schema}.boards WHERE id = 'board_a'",
            "SQLSTATE 23503",
        ),
        (
            "UPDATE {schema}.wiki_revisions SET markdown = 'replace' WHERE page_id = 'page_a'",
            INSUFFICIENT_PRIVILEGE,
        ),
        (
            "DELETE FROM {schema}.blob_states WHERE key = '{key}'",
            INSUFFICIENT_PRIVILEGE,
        ),
    ] {
        assert_eq!(
            sqlstate(runtime.batch_execute(&sql(statement))).as_deref(),
            Some(expected),
            "{statement}"
        );
    }
    let mut migrator = workspace.migrator()?;
    for statement in [
        "DELETE FROM {schema}.wiki_pages WHERE id = 'page_a'",
        "DELETE FROM {schema}.blob_states WHERE key = '{key}'",
    ] {
        assert_eq!(
            sqlstate(migrator.batch_execute(&sql(statement))).as_deref(),
            Some("SQLSTATE 23503")
        );
    }

    let delete_reply = sql("DELETE FROM {schema}.comments WHERE id = 'reply'");
    assert_eq!(
        sqlstate(runtime.batch_execute(&delete_reply)).as_deref(),
        Some(INSUFFICIENT_PRIVILEGE)
    );
    migrator
        .batch_execute(&delete_reply)
        .map_err(safe("delete a resolving reply"))?;
    let cascaded: bool = runtime.query_one(&sql(
        "SELECT NOT EXISTS (SELECT 1 FROM {schema}.attachments)
           AND NOT EXISTS (SELECT 1 FROM {schema}.comment_revisions)
           AND EXISTS (SELECT 1 FROM {schema}.comments WHERE id = 'root'
                       AND resolved_by_comment IS NULL AND data::jsonb = '{\"body\":\"keep\"}'::jsonb)
           AND EXISTS (SELECT 1 FROM {schema}.blob_erasure_sources WHERE comment_id = 'reply')
           AND EXISTS (SELECT 1 FROM {schema}.blob_erasures WHERE generation = 7)"
    ), &[]).map_err(safe("check the comment cascades and pending erasure"))?.try_get(0)
        .map_err(safe("read the comment cascade check"))?;
    assert!(
        cascaded,
        "comment deletion did not preserve the root and pending erasure"
    );

    runtime
        .batch_execute(&sql(
            "DELETE FROM {schema}.blob_erasures WHERE key = '{key}'",
        ))
        .map_err(safe("complete a pending erasure"))?;
    let remaining: i64 = runtime
        .query_one(
            &sql("SELECT count(*) FROM {schema}.blob_erasure_sources"),
            &[],
        )
        .map_err(safe("check the erasure source cascade"))?
        .try_get(0)
        .map_err(safe("read the erasure source count"))?;
    assert_eq!(remaining, 0);
    Ok(())
}

fn slug_rows(client: &mut Client, schema: &str) -> Result<Vec<String>, String> {
    client
        .query_one(
            &format!(
                "SELECT ARRAY(SELECT to_jsonb(board)::text FROM {schema}.boards board ORDER BY id) \
                     || ARRAY(SELECT to_jsonb(alias)::text FROM {schema}.board_aliases alias ORDER BY slug)"
            ),
            &[],
        )
        .map_err(safe("query the slug rows"))?
        .try_get(0)
        .map_err(safe("read the slug rows"))
}

#[test]
fn a_version_three_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = version_three_workspace()?;
    let schema = &workspace.schema;
    let mut runtime = workspace.runtime()?;
    seed_slug_owner(&mut runtime, schema)?;
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases VALUES ('CURRENT', 'board_a')"
        ))
        .map_err(safe("insert a version 3 same-board alias"))?;
    let before = slug_rows(&mut runtime, schema)?;
    let mut expected_meta = meta(&mut runtime, schema)?;
    expected_meta.insert("postgres_schema".into(), CURRENT_VERSION.to_string());
    expected_meta.insert("sqlite_schema".into(), SCHEMA_VERSION.to_string());

    for _ in 0..2 {
        migrate(&workspace.migrator_config(), NoTls, schema)?;
        assert!(
            meta(&mut runtime, schema)? == expected_meta,
            "the version 3 upgrade did not change only the schema versions"
        );
        assert!(
            slug_rows(&mut runtime, schema)? == before,
            "the version 3 upgrade changed existing slug rows"
        );
        let locks: Vec<String> = workspace
            .migrator()?
            .query_one(
                &format!("SELECT ARRAY(SELECT slug FROM {schema}.board_slug_locks ORDER BY slug)"),
                &[],
            )
            .map_err(safe("query the seeded slug locks"))?
            .try_get(0)
            .map_err(safe("read the seeded slug locks"))?;
        assert!(
            locks == ["current", "old"],
            "the version 3 upgrade did not seed one lock per folded slug"
        );
    }
    assert!(
        sqlstate(insert_board(&mut runtime, schema, "board_b", "OLD")).as_deref()
            == Some(SLUG_RESERVED),
        "the version 3 upgrade did not protect an existing alias"
    );
    Ok(())
}

#[test]
fn a_stale_runtime_snapshot_cannot_claim_a_slug_seeded_on_upgrade() -> TestResult {
    let workspace = version_three_workspace()?;
    let schema = &workspace.schema;
    let mut writer = workspace.runtime()?;
    seed_slug_owner(&mut writer, schema)?;
    let mut runtime = workspace.runtime()?;
    let mut stale = runtime
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .map_err(safe("start the stale snapshot"))?;
    stale
        .batch_execute(&format!("SELECT key FROM {schema}.meta"))
        .map_err(safe("take the snapshot before the slug assignment"))?;
    insert_board(&mut writer, schema, "board_b", "Shared")
        .map_err(safe("assign a board slug after the snapshot"))?;
    migrate(&workspace.migrator_config(), NoTls, schema)?;
    let claim = stale.batch_execute(&format!(
        "INSERT INTO {schema}.board_aliases VALUES ('sHARED', 'board_a')"
    ));
    assert!(
        sqlstate(claim).as_deref() == Some(SERIALIZATION_FAILURE),
        "the stale snapshot did not reject the conflicting alias with SQLSTATE 40001"
    );
    stale.rollback().map_err(safe("close the stale snapshot"))?;
    Ok(())
}

#[test]
fn a_version_three_workspace_with_a_slug_conflict_cannot_upgrade() -> TestResult {
    let workspace = version_three_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    seed_slug_owner(&mut runtime, schema)?;
    insert_board(&mut runtime, schema, "board_b", "oLD")
        .map_err(safe("insert a version 3 slug conflict"))?;
    let before = slug_rows(&mut runtime, schema)?;
    let before_meta = meta(&mut runtime, schema)?;

    let result = migrate(&workspace.migrator_config(), NoTls, schema);
    assert!(
        matches!(result, Err(MigrateError::Database { sqlstate: Some(code) }) if code == "FB001"),
        "migration did not reject the existing slug conflict"
    );
    assert!(
        meta(&mut runtime, schema)? == before_meta,
        "the rejected migration changed version 3 metadata"
    );
    assert!(
        slug_rows(&mut runtime, schema)? == before,
        "the rejected migration changed existing slug rows"
    );

    let rolled_back: bool = migrator
        .query_one(
            "SELECT to_regclass($1) IS NULL AND to_regprocedure($2) IS NULL \
             AND NOT EXISTS (SELECT 1 FROM pg_trigger WHERE NOT tgisinternal \
             AND tgrelid IN (to_regclass($3), to_regclass($4)))",
            &[
                &format!("{schema}.board_slug_locks"),
                &format!("{schema}.guard_board_slug()"),
                &format!("{schema}.boards"),
                &format!("{schema}.board_aliases"),
            ],
        )
        .map_err(safe("query the schema after the rejected migration"))?
        .try_get(0)
        .map_err(safe("read whether migration 0004 objects remain"))?;
    assert!(rolled_back, "the rejected migration left version 4 objects");
    Ok(())
}

#[test]
fn a_corrupt_version_three_workspace_is_not_upgraded() -> TestResult {
    let workspace = version_three_workspace()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!("DROP INDEX {schema}.boards_slug_nocase"))
        .map_err(safe("drop a version 3 index"))?;
    let before = meta(&mut migrator, schema)?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "migration accepted a corrupt version 3 workspace"
    );
    assert!(
        meta(&mut migrator, schema)? == before,
        "the refused version 3 upgrade changed metadata"
    );
    Ok(())
}

#[test]
fn fresh_workspaces_refuse_nonrelation_objects() -> TestResult {
    for definition in [
        "CREATE COLLATION {schema}.\"C\" FROM pg_catalog.\"C\"",
        "CREATE DOMAIN {schema}.text AS pg_catalog.text",
        "CREATE FUNCTION {schema}.lower(pg_catalog.text) RETURNS pg_catalog.text \
            LANGUAGE sql IMMUTABLE AS 'SELECT $1'",
        "CREATE OPERATOR {schema}.= (FUNCTION = pg_catalog.texteq, \
            LEFTARG = pg_catalog.text, RIGHTARG = pg_catalog.text)",
    ] {
        let workspace = Workspace::new()?;
        let schema = &workspace.schema;
        let mut migrator = workspace.migrator()?;
        migrator
            .batch_execute(&definition.replace("{schema}", schema))
            .map_err(safe("create an unrelated object"))?;
        assert!(
            migrate(&workspace.migrator_config(), NoTls, schema)
                == Err(MigrateError::SchemaNotEmpty),
            "migration accepted a foreign object in a fresh workspace"
        );
        assert!(
            tables(&mut migrator, schema)?.is_empty(),
            "migration created application tables in a nonempty schema"
        );
    }
    Ok(())
}

#[test]
fn current_workspaces_refuse_a_dropped_index() -> TestResult {
    assert_current_workspace_refuses("DROP INDEX {schema}.agents_name_nocase")?;
    assert_current_workspace_refuses("DROP INDEX {schema}.deliveries_live_head_lane")?;
    assert_current_workspace_refuses("DROP INDEX {schema}.statuses_duplicate_role")?;
    assert_current_workspace_refuses("DROP INDEX {schema}.items_kind_title")
}

#[test]
fn current_workspaces_refuse_a_dropped_constraint() -> TestResult {
    assert_current_workspace_refuses(
        "ALTER TABLE {schema}.events DROP CONSTRAINT events_via_check",
    )?;
    assert_current_workspace_refuses(
        "ALTER TABLE {schema}.board_watches DROP CONSTRAINT board_watches_level_check",
    )?;
    assert_current_workspace_refuses(
        "ALTER TABLE {schema}.blob_states DROP CONSTRAINT blob_states_generation_check",
    )
}

#[test]
fn current_workspaces_refuse_a_workspace_collation() -> TestResult {
    for change in [
        "CREATE COLLATION {schema}.\"C\" FROM pg_catalog.\"C\"; \
            DROP INDEX {schema}.agents_name_nocase; \
            CREATE UNIQUE INDEX agents_name_nocase ON {schema}.agents \
                (pg_catalog.lower(name COLLATE pg_catalog.\"C\") COLLATE {schema}.\"C\" NULLS FIRST)",
        "CREATE COLLATION {schema}.\"C\" FROM pg_catalog.\"C\"; \
            ALTER TABLE {schema}.agents ALTER COLUMN display_name \
                TYPE pg_catalog.text COLLATE {schema}.\"C\"",
        "CREATE COLLATION {schema}.\"C\" FROM pg_catalog.\"C\"; \
            ALTER TABLE {schema}.boards ALTER COLUMN name TYPE pg_catalog.text COLLATE {schema}.\"C\"",
    ] {
        assert_current_workspace_refuses(change)?;
    }
    Ok(())
}

#[test]
fn current_workspaces_refuse_row_level_security() -> TestResult {
    assert_current_workspace_refuses("ALTER TABLE {schema}.messages ENABLE ROW LEVEL SECURITY")?;
    assert_current_workspace_refuses("ALTER TABLE {schema}.messages FORCE ROW LEVEL SECURITY")?;
    assert_current_workspace_refuses("ALTER TABLE {schema}.deliveries ENABLE ROW LEVEL SECURITY")?;
    assert_current_workspace_refuses("ALTER TABLE {schema}.deliveries FORCE ROW LEVEL SECURITY")?;
    assert_current_workspace_refuses("ALTER TABLE {schema}.boards ENABLE ROW LEVEL SECURITY")
}

#[test]
fn current_workspaces_refuse_disabled_foreign_key_triggers() -> TestResult {
    for table in ["messages", "deliveries", "board_watches", "favorites"] {
        let workspace = migrated()?;
        let schema = &workspace.schema;
        workspace
            .admin()?
            .batch_execute(&format!("ALTER TABLE {schema}.{table} DISABLE TRIGGER ALL"))
            .map_err(safe("disable foreign key triggers"))?;
        assert!(
            migrate(&workspace.migrator_config(), NoTls, schema)
                == Err(MigrateError::SchemaCorrupt),
            "migration accepted disabled foreign key triggers"
        );
        assert_eq!(
            open_runtime(&mut workspace.runtime()?, schema, None),
            Err(RuntimeOpenError::SchemaCorrupt),
            "runtime open accepted disabled foreign key triggers"
        );
    }
    Ok(())
}

#[test]
fn current_workspaces_refuse_changed_slug_triggers() -> TestResult {
    assert_current_workspace_refuses(
        "DROP TRIGGER boards_slug_not_alias_insert ON {schema}.boards",
    )?;
    assert_current_workspace_refuses(
        "ALTER TABLE {schema}.board_aliases DISABLE TRIGGER board_aliases_not_current_slug_update",
    )?;
    assert_current_workspace_refuses(
        "ALTER TABLE {schema}.meta DISABLE TRIGGER meta_lock_update_delete",
    )
}

#[test]
fn current_workspaces_refuse_a_changed_slug_function() -> TestResult {
    assert_current_workspace_refuses(
        "ALTER FUNCTION {schema}.guard_board_slug() RESET search_path",
    )?;
    assert_current_workspace_refuses(
        "CREATE OR REPLACE FUNCTION {schema}.guard_board_slug() RETURNS pg_catalog.trigger \
         LANGUAGE plpgsql VOLATILE SECURITY DEFINER SET search_path TO '' \
         AS 'BEGIN RETURN NEW; END;'",
    )?;
    assert_current_workspace_refuses(
        "ALTER FUNCTION {schema}.guard_board_slug() SECURITY INVOKER",
    )?;
    // Only an administrator can give the function to another role.
    assert_current_workspace_refuses_as(
        "ALTER FUNCTION {schema}.guard_board_slug() OWNER TO {schema}_rt",
        true,
    )
}

#[test]
fn current_workspaces_refuse_migration_lock_privileges() -> TestResult {
    assert_current_workspace_refuses("GRANT SELECT ON {schema}.migration_lock TO PUBLIC")?;
    assert_current_workspace_refuses("GRANT SELECT ON {schema}.migration_lock TO {schema}_rt")
}

#[test]
fn slug_guards_do_not_inherit_runtime_privileges() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = &workspace.schema;
    let mut runtime = workspace.runtime()?;
    let role: String = runtime
        .query_one("SELECT pg_catalog.quote_ident(CURRENT_USER)", &[])
        .map_err(safe("query the runtime role identifier"))?
        .try_get(0)
        .map_err(safe("read the runtime role identifier"))?;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} \
             GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {role}, PUBLIC; \
             ALTER DEFAULT PRIVILEGES IN SCHEMA {schema} \
             GRANT EXECUTE ON FUNCTIONS TO {role}"
        ))
        .map_err(safe("set workspace default grants"))?;
    migrate(&workspace.migrator_config(), NoTls, schema)?;
    seed_slug_owner(&mut runtime, schema)?;
    runtime
        .batch_execute(&format!(
            "UPDATE {schema}.boards SET slug = 'OLD' WHERE id = 'board_a'; \
             UPDATE {schema}.board_aliases SET slug = 'Prior' WHERE slug = 'Old'"
        ))
        .map_err(safe("update slugs as the runtime role"))?;
    let locks = format!("{schema}.board_slug_locks");
    for statement in [
        format!("SELECT slug FROM {locks}"),
        format!("INSERT INTO {locks} VALUES ('direct')"),
        format!("UPDATE {locks} SET slug = 'direct'"),
        format!("DELETE FROM {locks}"),
    ] {
        assert!(
            sqlstate(runtime.batch_execute(&statement)).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
            "the runtime role accessed the internal slug locks"
        );
    }
    runtime
        .batch_execute("CREATE TEMP TABLE guard_fixture (slug pg_catalog.text)")
        .map_err(safe("create the runtime temporary table"))?;
    let attach = runtime.batch_execute(&format!(
        "CREATE TRIGGER guard_fixture BEFORE INSERT ON pg_temp.guard_fixture \
         FOR EACH ROW EXECUTE FUNCTION {schema}.guard_board_slug()"
    ));
    assert!(
        sqlstate(attach).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
        "the runtime role attached the workspace guard function to a temporary table"
    );
    Ok(())
}

#[test]
fn current_workspaces_refuse_non_owner_slug_lock_privileges() -> TestResult {
    assert_current_workspace_refuses("GRANT DELETE ON {schema}.board_slug_locks TO PUBLIC")?;
    assert_current_workspace_refuses("GRANT UPDATE (slug) ON {schema}.board_slug_locks TO PUBLIC")
}

#[test]
fn current_workspaces_refuse_non_owner_slug_guard_execute() -> TestResult {
    assert_current_workspace_refuses(
        "GRANT EXECUTE ON FUNCTION {schema}.guard_board_slug() TO PUBLIC",
    )
}

#[test]
fn current_workspaces_require_slug_guard_definer_privileges() -> TestResult {
    for change in [
        "REVOKE SELECT ON {schema}.board_slug_locks FROM CURRENT_USER",
        "REVOKE INSERT ON {schema}.board_slug_locks FROM CURRENT_USER",
        "REVOKE UPDATE ON {schema}.board_slug_locks FROM CURRENT_USER",
        "REVOKE SELECT ON {schema}.boards FROM CURRENT_USER",
        "REVOKE SELECT ON {schema}.board_aliases FROM CURRENT_USER",
    ] {
        assert_current_workspace_refuses(change)?;
    }
    Ok(())
}

fn assert_current_workspace_refuses(change: &str) -> TestResult {
    assert_current_workspace_refuses_as(change, false)
}

/// Runs `change` as the migrator, or as the administrator when `as_admin`,
/// and checks that migration and runtime open both refuse the workspace.
fn assert_current_workspace_refuses_as(change: &str, as_admin: bool) -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut changer = if as_admin {
        workspace.admin()?
    } else {
        workspace.migrator()?
    };
    changer
        .batch_execute(&change.replace("{schema}", schema))
        .map_err(safe("change the workspace schema"))?;
    let before = meta(&mut migrator, schema)?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "migration accepted a changed current schema"
    );
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt),
        "runtime open accepted a changed current schema"
    );
    assert!(
        meta(&mut migrator, schema)? == before,
        "migration changed metadata"
    );
    Ok(())
}

#[test]
fn a_current_workspace_must_have_all_ported_tables() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    migrator
        .batch_execute(&format!("DROP TABLE {schema}.wiki_revisions"))
        .map_err(safe("remove a required table"))?;
    assert!(
        migrate(&workspace.migrator_config(), NoTls, schema) == Err(MigrateError::SchemaCorrupt),
        "migration accepted a current workspace with a missing table"
    );
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt),
        "runtime open accepted a current workspace with a missing table"
    );
    assert!(
        tables(&mut migrator, schema)?
            .iter()
            .map(String::as_str)
            .eq(PORTED
                .into_iter()
                .filter(|&table| table != "wiki_revisions")),
        "migration changed the incomplete schema"
    );
    Ok(())
}

#[test]
fn invalid_metadata_is_not_repaired_by_migration() -> TestResult {
    for (change, expected) in [
        (
            "DELETE FROM {meta} WHERE key = 'store_id'",
            MigrateError::SchemaCorrupt,
        ),
        (
            "UPDATE {meta} SET value = 'invalid' WHERE key = 'store_id'",
            MigrateError::SchemaCorrupt,
        ),
        (
            "UPDATE {meta} SET value = '42' WHERE key = 'sqlite_schema'",
            MigrateError::SchemaCorrupt,
        ),
        (
            "UPDATE {meta} SET value = '0' WHERE key = 'postgres_schema'",
            MigrateError::VersionUnreadable,
        ),
        (
            "DELETE FROM {meta} WHERE key = 'postgres_schema'",
            MigrateError::VersionUnreadable,
        ),
        (
            "UPDATE {meta} SET value = '0' || value WHERE key = 'postgres_schema'",
            MigrateError::SchemaCorrupt,
        ),
    ] {
        let workspace = migrated()?;
        let schema = &workspace.schema;
        let mut migrator = workspace.migrator()?;
        migrator
            .batch_execute(&change.replace("{meta}", &format!("{schema}.meta")))
            .map_err(safe("corrupt the workspace metadata"))?;
        let before = meta(&mut migrator, schema)?;
        assert!(
            migrate(&workspace.migrator_config(), NoTls, schema) == Err(expected.clone()),
            "migration did not reject corrupt metadata"
        );
        assert_eq!(
            open_runtime(&mut workspace.runtime()?, schema, None),
            Err(if expected == MigrateError::VersionUnreadable {
                RuntimeOpenError::VersionUnreadable
            } else {
                RuntimeOpenError::SchemaCorrupt
            }),
            "runtime open accepted corrupt metadata"
        );
        assert!(
            meta(&mut migrator, schema)? == before,
            "a refused migration changed metadata"
        );
    }
    Ok(())
}

#[test]
fn concurrent_migrators_override_repeatable_read_and_read_only_defaults() -> TestResult {
    let workspace = Workspace::new()?;
    let mut config = workspace.migrator_config();
    config.options(
        "-c default_transaction_isolation=repeatable\\ read -c default_transaction_read_only=on",
    );
    let mut holder = workspace.migrator()?;
    let mut observer = workspace.admin()?;
    let schema = workspace.schema.as_str();
    let lock = format!("{schema}.migration_lock");
    let oid: u32 = observer
        .query_one(
            "SELECT $1::pg_catalog.text::pg_catalog.regclass::pg_catalog.oid",
            &[&lock],
        )
        .map_err(safe("resolve the migration lock"))?
        .try_get(0)
        .map_err(safe("read the migration lock OID"))?;
    thread::scope(|scope| -> TestResult {
        let mut guard = holder
            .transaction()
            .map_err(safe("start the lock holder"))?;
        guard
            .batch_execute(&format!(
                "LOCK TABLE {schema}.migration_lock IN EXCLUSIVE MODE"
            ))
            .map_err(safe("hold the migration lock"))?;
        let workers: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| migrate(&config, NoTls, schema)))
            .collect();
        let deadline = Instant::now() + Duration::from_secs(3);
        let both_waited = loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT pg_catalog.count(*) = 2 FROM pg_catalog.pg_locks \
                     WHERE relation = $1 \
                       AND locktype = 'relation' AND mode = 'ExclusiveLock' AND NOT granted",
                    &[&oid],
                )
                .map_err(safe("check both migrators are waiting"))?
                .try_get(0)
                .map_err(safe("read whether both migrators are waiting"))?;
            if waiting || Instant::now() >= deadline {
                break waiting;
            }
            thread::sleep(Duration::from_millis(10));
        };
        guard.commit().map_err(safe("release the migration lock"))?;
        assert!(both_waited, "both migrators must wait for the lock");
        for worker in workers {
            let result = worker.join().map_err(|_| "a migrator thread stopped")?;
            // Under contention the peer can hold the lock past a waiter's
            // budget. A fresh migration gets its own lock wait and snapshot.
            let result = match result {
                Err(MigrateError::LockTimeout) => migrate(&config, NoTls, schema),
                result => result,
            };
            if let Err(err) = result {
                panic!("a concurrent migration failed: {err:?}");
            }
        }
        Ok(())
    })?;
    assert!(
        tables(&mut observer, schema)? == PORTED,
        "the ported tables are incomplete"
    );
    Ok(())
}

#[test]
fn runtime_open_rejects_ddl_committed_while_it_waits() -> TestResult {
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let meta = format!("{schema}.meta");
    let mut holder = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    runtime
        .batch_execute("SET default_transaction_isolation TO 'repeatable read'")
        .map_err(safe("set the runtime isolation default"))?;
    thread::scope(|scope| -> TestResult {
        let mut ddl = holder.transaction().map_err(safe("start schema change"))?;
        ddl.batch_execute(&format!("ALTER TABLE {meta} DROP CONSTRAINT meta_pkey"))
            .map_err(safe("drop the metadata primary key"))?;
        let open = scope.spawn(move || open_runtime(&mut runtime, schema, None));
        let deadline = Instant::now() + Duration::from_secs(3);
        let waited = loop {
            let waiting: bool = ddl
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
                     WHERE relation = $1::pg_catalog.text::pg_catalog.regclass \
                       AND locktype = 'relation' AND mode = 'AccessShareLock' AND NOT granted)",
                    &[&meta],
                )
                .map_err(safe("check whether runtime open is waiting"))?
                .try_get(0)
                .map_err(safe("read the runtime lock check"))?;
            if waiting || open.is_finished() || Instant::now() >= deadline {
                break waiting;
            }
            thread::sleep(Duration::from_millis(10));
        };
        ddl.commit().map_err(safe("commit the schema change"))?;
        assert!(waited, "runtime open did not wait for the schema change");
        assert_eq!(
            open.join().map_err(|_| "the runtime open thread stopped")?,
            Err(RuntimeOpenError::SchemaCorrupt),
            "runtime open accepted the schema after the primary key was dropped"
        );
        Ok(())
    })
}

/// The stored `store_id` of `workspace`.
fn store_id(workspace: &Workspace) -> Result<StoreId, Box<dyn Error>> {
    Ok(meta(&mut workspace.migrator()?, &workspace.schema)?
        .remove("store_id")
        .ok_or("no store_id")?
        .parse()
        .map_err(|_| "store_id is not valid")?)
}

/// The SQL that gives the name of `workspace` to `replacement`, and the SQL
/// that gives both names back.
fn swap_names(workspace: &str, replacement: &str) -> (String, String) {
    let moved = format!("{workspace}_moved");
    (
        format!(
            "ALTER SCHEMA {workspace} RENAME TO {moved}; \
             ALTER SCHEMA {replacement} RENAME TO {workspace}"
        ),
        format!(
            "ALTER SCHEMA {workspace} RENAME TO {replacement}; \
             ALTER SCHEMA {moved} RENAME TO {workspace}"
        ),
    )
}

/// Lets the runtime role of `workspace` read `replacement`, except its
/// `private` tables. Then runs `open_runtime` on `workspace` while another
/// session holds `table` and gives the workspace name to `replacement`. Returns
/// whether the open waited for `table`, and its result.
fn open_while_name_moves(
    workspace: &Workspace,
    replacement: &Workspace,
    table: &str,
    private: &[&str],
) -> Result<(bool, Result<StoreId, RuntimeOpenError>), Box<dyn Error>> {
    let (schema, other) = (workspace.schema.as_str(), replacement.schema.as_str());
    let (swap, restore) = swap_names(schema, other);
    let private = private
        .iter()
        .map(|table| format!("{other}.{table}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut admin = workspace.admin()?;
    // The replacement is readable, so only the relation checks can refuse it.
    admin
        .batch_execute(&format!(
            "GRANT USAGE ON SCHEMA {other} TO {schema}_rt; \
             GRANT SELECT ON ALL TABLES IN SCHEMA {other} TO {schema}_rt; \
             REVOKE SELECT ON {private} FROM {schema}_rt"
        ))
        .map_err(safe("let the runtime role read the replacement"))?;
    let held: u32 = admin
        .query_one(&format!("SELECT '{schema}.{table}'::regclass::oid"), &[])
        .map_err(safe("find the held table"))?
        .try_get(0)
        .map_err(safe("read the held table"))?;
    let mut runtime = workspace.runtime()?;
    let result = thread::scope(|scope| -> Result<_, Box<dyn Error>> {
        let mut rename = admin.transaction().map_err(safe("start the rename"))?;
        rename
            .batch_execute(&format!(
                "LOCK TABLE {schema}.{table} IN ACCESS EXCLUSIVE MODE; {swap}"
            ))
            .map_err(safe("move the workspace name"))?;
        let open = scope.spawn(move || open_runtime(&mut runtime, schema, None));
        let deadline = Instant::now() + Duration::from_secs(3);
        let waited = loop {
            let waiting: bool = rename
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks \
                     WHERE relation = $1 AND locktype = 'relation' \
                       AND mode = 'AccessShareLock' AND NOT granted)",
                    &[&held],
                )
                .map_err(safe("check whether runtime open is waiting"))?
                .try_get(0)
                .map_err(safe("read the runtime lock check"))?;
            if waiting || open.is_finished() || Instant::now() >= deadline {
                break waiting;
            }
            thread::sleep(Duration::from_millis(10));
        };
        rename.commit().map_err(safe("commit the rename"))?;
        let result = open.join().map_err(|_| "the runtime open thread stopped")?;
        Ok((waited, result))
    });
    // Restore the names, so each fixture drops its own schema.
    admin
        .batch_execute(&restore)
        .map_err(safe("restore the workspace names"))?;
    result
}

#[test]
fn runtime_open_rejects_a_workspace_name_moved_while_it_waits() -> TestResult {
    let workspace = migrated()?;
    let replacement = Workspace::new()?;
    let (swap, restore) = swap_names(&workspace.schema, &replacement.schema);
    let mut admin = workspace.admin()?;
    // Migrate the replacement under the workspace name: the slug guard SQL
    // holds that name, so the replacement passes the catalog checks there.
    admin
        .batch_execute(&swap)
        .map_err(safe("give the replacement the workspace name"))?;
    let migrated_replacement = migrate(&replacement.migrator_config(), NoTls, &workspace.schema);
    admin
        .batch_execute(&restore)
        .map_err(safe("restore the workspace names"))?;
    migrated_replacement?;
    let (waited, result) = open_while_name_moves(
        &workspace,
        &replacement,
        "statuses",
        &["migration_lock", "board_slug_locks", "item_key_locks"],
    )?;
    assert!(waited, "runtime open did not wait for the rename");
    assert_eq!(
        result,
        Err(RuntimeOpenError::SchemaCorrupt),
        "runtime open read metadata from a relation it did not lock"
    );
    Ok(())
}

#[test]
fn runtime_open_rejects_an_older_workspace_swapped_in_while_it_waits() -> TestResult {
    let workspace = migrated()?;
    let replacement = version_one_workspace()?;
    // `messages` is locked before the version read; `meta` is locked after it.
    let (waited, result) =
        open_while_name_moves(&workspace, &replacement, "messages", &["migration_lock"])?;
    assert!(waited, "runtime open did not wait for the rename");
    assert_eq!(
        result,
        Err(RuntimeOpenError::SchemaCorrupt),
        "runtime open read the version of a relation it did not lock"
    );
    Ok(())
}

#[test]
fn runtime_open_refuses_a_malformed_meta_table() -> TestResult {
    for change in [
        "ALTER TABLE {schema}.meta RENAME COLUMN value TO stored",
        "ALTER TABLE {schema}.meta RENAME COLUMN key TO name",
        "ALTER TABLE {schema}.meta ALTER COLUMN value TYPE pg_catalog.varchar",
    ] {
        let workspace = migrated()?;
        let schema = &workspace.schema;
        workspace
            .migrator()?
            .batch_execute(&change.replace("{schema}", schema))
            .map_err(safe("change the meta layout"))?;
        assert_eq!(
            open_runtime(&mut workspace.runtime()?, schema, None),
            Err(RuntimeOpenError::SchemaCorrupt),
            "runtime open did not refuse a malformed meta table"
        );
    }
    Ok(())
}

#[test]
fn runtime_open_reports_row_security_on_meta_as_corrupt() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    migrator
        .batch_execute(&format!(
            "ALTER TABLE {schema}.meta ENABLE ROW LEVEL SECURITY"
        ))
        .map_err(safe("enable row security on meta"))?;
    let enabled = open_runtime(&mut runtime, schema, None);
    migrator
        .batch_execute(&format!(
            "ALTER TABLE {schema}.meta DISABLE ROW LEVEL SECURITY;
             ALTER TABLE {schema}.meta FORCE ROW LEVEL SECURITY;
             UPDATE {schema}.meta SET value = '2' WHERE key = 'postgres_schema'"
        ))
        .map_err(safe("force row security on meta and set an older version"))?;
    let forced = open_runtime(&mut runtime, schema, None);
    assert_eq!([enabled, forced], [Err(RuntimeOpenError::SchemaCorrupt); 2]);
    Ok(())
}

#[test]
fn runtime_open_reports_noncanonical_versions_as_corrupt() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    let results = ["02".to_owned(), format!("0{}", CURRENT_VERSION + 1)].map(|value| {
        migrator
            .execute(
                &format!("UPDATE {schema}.meta SET value = $1 WHERE key = 'postgres_schema'"),
                &[&value],
            )
            .map_err(safe("set a noncanonical version"))?;
        Ok::<_, String>(open_runtime(&mut runtime, schema, None))
    });
    let [older, newer] = results;
    assert_eq!([older?, newer?], [Err(RuntimeOpenError::SchemaCorrupt); 2]);
    Ok(())
}

#[test]
fn runtime_open_reports_a_meta_view_as_corrupt() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    workspace
        .migrator()?
        .batch_execute(&format!(
            "ALTER TABLE {schema}.meta RENAME TO meta_table;
             CREATE VIEW {schema}.meta AS SELECT key, value FROM {schema}.meta_table;
             GRANT SELECT ON {schema}.meta TO {schema}_rt"
        ))
        .map_err(safe("replace meta with a view"))?;
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt)
    );
    Ok(())
}

#[test]
fn runtime_open_lock_waits_time_out_and_can_retry() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut holder = workspace.migrator()?;
    let mut guard = holder
        .transaction()
        .map_err(safe("start the lock holder"))?;
    guard
        .batch_execute(&format!(
            "LOCK TABLE {schema}.statuses IN ACCESS EXCLUSIVE MODE"
        ))
        .map_err(safe("hold an exclusive table lock"))?;
    // An independent deadline: without the 5 s lock timeout, the open fails
    // at 10 s with another error instead of waiting without limit.
    let mut runtime = workspace.runtime()?;
    runtime
        .batch_execute("SET statement_timeout = '10s'")
        .map_err(safe("set the runtime statement timeout"))?;
    let started = Instant::now();
    assert_eq!(
        open_runtime(&mut runtime, schema, None),
        Err(RuntimeOpenError::LockTimeout)
    );
    let waited = started.elapsed();
    assert!(
        (Duration::from_millis(4500)..Duration::from_secs(10)).contains(&waited),
        "runtime open did not wait about 5 s"
    );
    guard.rollback().map_err(safe("release the table lock"))?;
    assert_eq!(
        open_runtime(&mut runtime, schema, None),
        Ok(store_id(&workspace)?)
    );
    Ok(())
}

#[test]
fn runtime_open_refuses_older_workspaces_without_changes() -> TestResult {
    for (workspace, found) in [
        (version_one_workspace()?, 1),
        (version_two_workspace()?, 2),
        (version_three_workspace()?, 3),
        (version_four_workspace()?, 4),
    ] {
        let schema = &workspace.schema;
        let mut migrator = workspace.migrator()?;
        migrator
            .batch_execute(&format!(
                "GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {schema}_rt; \
                 REVOKE SELECT ON {schema}.migration_lock FROM {schema}_rt"
            ))
            .map_err(safe("grant runtime reads"))?;
        let (meta_before, tables_before) =
            (meta(&mut migrator, schema)?, tables(&mut migrator, schema)?);
        assert_eq!(
            open_runtime(&mut workspace.runtime()?, schema, None),
            Err(RuntimeOpenError::Older { found }),
            "runtime open accepted an older workspace"
        );
        assert!(
            meta(&mut migrator, schema)? == meta_before
                && tables(&mut migrator, schema)? == tables_before,
            "runtime open changed an older workspace"
        );
    }
    Ok(())
}

#[test]
fn a_contended_migration_times_out_and_can_retry() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = workspace.schema.as_str();
    let mut holder = workspace.migrator()?;
    let mut config = workspace.migrator_config();
    config.options("-c statement_timeout=10s");
    holder
        .batch_execute("CREATE TEMP TABLE caller_rows (value integer)")
        .map_err(safe("create the lock holder scratch table"))?;
    let mut guard = holder
        .transaction()
        .map_err(safe("start the lock holder"))?;
    guard
        .batch_execute(&format!(
            "INSERT INTO caller_rows VALUES (1); LOCK TABLE {schema}.migration_lock IN EXCLUSIVE MODE"
        ))
        .map_err(safe("hold the migration lock"))?;
    assert!(
        migrate(&config, NoTls, schema) == Err(MigrateError::LockTimeout),
        "a contended migration must return a retryable lock error"
    );
    guard
        .batch_execute("INSERT INTO caller_rows VALUES (2)")
        .map_err(safe("use the caller transaction after a migration timeout"))?;
    guard.commit().map_err(safe("release the migration lock"))?;
    let kept_both_rows: bool = holder
        .query_one("SELECT pg_catalog.count(*) = 2 FROM caller_rows", &[])
        .map_err(safe("check the caller rows after commit"))?
        .try_get(0)
        .map_err(safe("read the caller row check"))?;
    assert!(
        kept_both_rows,
        "the migration timeout changed the caller's work"
    );
    assert!(
        tables(&mut holder, schema)?.is_empty(),
        "a timed out migration wrote tables"
    );
    migrate(&config, NoTls, schema)?;
    Ok(())
}

#[test]
fn an_error_at_commit_has_an_unknown_outcome() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = workspace.schema.as_str();
    let fixture = Workspace::new()?;
    let fault = fixture.schema.as_str();
    let mut admin = fixture.admin()?;
    admin
        .batch_execute(&format!(
            "CREATE TABLE {fault}.commit_parent (id integer PRIMARY KEY);
             CREATE TABLE {fault}.commit_child (
                 parent_id integer REFERENCES {fault}.commit_parent(id)
                     DEFERRABLE INITIALLY DEFERRED
             );
             CREATE FUNCTION {fault}.defer_failure() RETURNS event_trigger
                 LANGUAGE plpgsql SECURITY DEFINER SET search_path TO pg_catalog AS $$
             BEGIN
                 IF EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger_ddl_commands()
                            WHERE objid = pg_catalog.to_regclass('{schema}.meta')::pg_catalog.oid) THEN
                     INSERT INTO {fault}.commit_child VALUES (1);
                 END IF;
             END;
             $$;
             CREATE EVENT TRIGGER {fault} ON ddl_command_end WHEN TAG IN ('CREATE TABLE')
                 EXECUTE FUNCTION {fault}.defer_failure();"
        ))
        .map_err(safe("set up the deferred commit failure"))?;
    let result = migrate(&workspace.migrator_config(), NoTls, schema);
    admin
        .batch_execute(&format!("DROP EVENT TRIGGER IF EXISTS {fault}"))
        .map_err(safe("drop the commit failure event trigger"))?;
    assert!(
        result
            == Err(MigrateError::CommitOutcomeUnknown {
                sqlstate: Some("23503".into())
            }),
        "a commit failure must report an unknown outcome"
    );
    Ok(())
}

#[test]
fn a_newer_schema_version_is_refused_and_left_unchanged() -> TestResult {
    let found = CURRENT_VERSION + 1;
    let workspace = migrated()?;
    let mut migrator = workspace.migrator()?;
    migrator
        .execute(
            &format!(
                "UPDATE {}.meta SET value = '{found}' WHERE key = 'postgres_schema'",
                workspace.schema
            ),
            &[],
        )
        .map_err(safe("set a newer version"))?;
    let before = meta(&mut migrator, &workspace.schema)?;
    let result = migrate(&workspace.migrator_config(), NoTls, &workspace.schema);
    assert!(
        result == Err(MigrateError::Newer { found }),
        "migration did not refuse the newer version"
    );
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, &workspace.schema, None),
        Err(RuntimeOpenError::Newer { found })
    );
    assert!(
        meta(&mut migrator, &workspace.schema)? == before,
        "a refused migration changed meta"
    );
    Ok(())
}

#[test]
fn the_runtime_role_cannot_migrate() -> TestResult {
    let workspace = Workspace::new()?;
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, &workspace.schema, None),
        Err(RuntimeOpenError::Older { found: 0 })
    );
    let result = migrate(&workspace.runtime_config(), NoTls, &workspace.schema);
    let denied = MigrateError::Database {
        sqlstate: Some("42501".to_owned()),
    };
    assert!(result == Err(denied), "the runtime role was not refused");
    assert!(
        tables(&mut workspace.admin()?, &workspace.schema)?.is_empty(),
        "the workspace schema must have no tables"
    );
    Ok(())
}

#[test]
fn a_session_that_cannot_use_the_workspace_schema_is_refused() -> TestResult {
    let workspace = Workspace::new()?;
    // The fixture names the runtime role `<schema>_rt`.
    let revoke = format!("REVOKE USAGE ON SCHEMA {0} FROM {0}_rt", workspace.schema);
    workspace
        .admin()?
        .batch_execute(&revoke)
        .map_err(safe("revoke usage"))?;
    let result = migrate(&workspace.runtime_config(), NoTls, &workspace.schema);
    assert!(
        result == Err(MigrateError::SchemaNotCurrent),
        "migration did not refuse an inaccessible schema"
    );
    assert!(
        tables(&mut workspace.admin()?, &workspace.schema)?.is_empty(),
        "the workspace schema must have no tables"
    );
    Ok(())
}

#[test]
fn a_runtime_role_cannot_lock_a_workspace_migration_table() -> TestResult {
    let workspace = Workspace::new()?;
    let other_workspace = Workspace::new()?;
    let mut runtime = workspace.runtime()?;
    for target in [&workspace, &other_workspace] {
        let schema = &target.schema;
        let mut transaction = runtime
            .transaction()
            .map_err(safe("start a runtime transaction"))?;
        for mode in ["EXCLUSIVE", "ROW SHARE", "ACCESS SHARE"] {
            let mut attempt = transaction
                .transaction()
                .map_err(safe("start a lock attempt"))?;
            let result = attempt.batch_execute(&format!(
                "LOCK TABLE {schema}.migration_lock IN {mode} MODE NOWAIT"
            ));
            assert!(
                sqlstate(result).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
                "runtime has access to the private migration table"
            );
            attempt.rollback().map_err(safe("end the lock attempt"))?;
        }
        migrate(&target.migrator_config(), NoTls, schema)?;
        transaction
            .rollback()
            .map_err(safe("end the runtime transaction"))?;
    }
    Ok(())
}

#[test]
fn the_runtime_role_reaches_only_its_own_workspace_and_runs_no_ddl() -> TestResult {
    let a = migrated()?;
    let b = migrated()?;
    let mut runtime = a.runtime()?;
    let (own, other) = (&a.schema, &b.schema);

    // Its own workspace: read and write data, also through an identity column.
    runtime
        .execute(&insert_agent(own, "agent_a", "Alice", 1), &[])
        .map_err(safe("insert an own agent"))?;
    runtime
        .execute(
            &format!(
                "INSERT INTO {own}.messages (id, recipient, body, kind, created_at, data) \
                 VALUES ('m1', 'agent_a', 'b', 'k', 1, '{{}}')"
            ),
            &[],
        )
        .map_err(safe("insert an own message"))?;
    runtime
        .query_one(&format!("SELECT count(*) FROM {own}.meta"), &[])
        .map_err(safe("read own meta"))?;
    for write in [
        format!("INSERT INTO {own}.meta VALUES ('runtime_key', 'value')"),
        format!("UPDATE {own}.meta SET value = 'value' WHERE key = 'postgres_schema'"),
        format!("DELETE FROM {own}.meta WHERE key = 'postgres_schema'"),
    ] {
        assert!(
            sqlstate(runtime.batch_execute(&write)).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
            "runtime has write access to meta"
        );
    }
    let lock_write = runtime.batch_execute(&format!(
        "INSERT INTO {own}.board_slug_locks VALUES ('extra')"
    ));
    assert!(
        sqlstate(lock_write).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
        "runtime has direct write access to the slug lock table"
    );

    // The other workspace: no read and no write.
    let read = runtime.query(&format!("SELECT count(*) FROM {other}.meta"), &[]);
    assert!(
        sqlstate(read).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
        "runtime read access to another workspace was not refused"
    );
    let write = runtime.execute(&insert_agent(other, "agent_x", "Xavier", 2), &[]);
    assert!(
        sqlstate(write).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
        "runtime write access to another workspace was not refused"
    );

    // No DDL, also in its own workspace.
    for ddl in [
        format!("CREATE TABLE {own}.extra (id bigint)"),
        format!("ALTER TABLE {own}.meta ADD COLUMN extra bigint"),
        format!("DROP TABLE {own}.events"),
        format!("TRUNCATE {own}.events"),
    ] {
        assert!(
            sqlstate(runtime.batch_execute(&ddl)).as_deref() == Some(INSUFFICIENT_PRIVILEGE),
            "runtime DDL was not refused"
        );
    }
    Ok(())
}

#[test]
fn runtime_open_checks_the_explicit_workspace_and_preserves_session_settings() -> TestResult {
    let workspace = migrated()?;
    let other = migrated()?;
    let schema = &workspace.schema;
    let expected = store_id(&workspace)?;
    let mut runtime = workspace.runtime()?;
    runtime
        .batch_execute(&format!(
            "SET search_path TO {schema}; SET quote_all_identifiers TO on; \
             SET default_transaction_read_only TO on"
        ))
        .map_err(safe("set runtime session options"))?;
    assert_eq!(open_runtime(&mut runtime, schema, None), Ok(expected));
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, Some(expected)),
        Ok(expected)
    );
    assert_eq!(
        open_runtime(&mut runtime, schema, Some(store_id(&other)?)),
        Err(RuntimeOpenError::StoreIdMismatch),
        "runtime open accepted a workspace with another store_id"
    );
    let denied = runtime
        .query_one(&format!("SELECT count(*) FROM {}.meta", other.schema), &[])
        .err()
        .ok_or("the other workspace allowed the runtime to read its metadata")?;
    assert_eq!(denied.code(), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    let server_message = denied
        .as_db_error()
        .ok_or("the permission error did not come from PostgreSQL")?
        .message();
    let error = open_runtime(&mut runtime, &other.schema, None)
        .expect_err("runtime open accepted a workspace without access");
    assert_eq!(error, RuntimeOpenError::PermissionDenied);
    let rendered = format!("{error:?} {error}");
    assert!(
        !rendered.contains(&other.schema),
        "error exposed the schema name"
    );
    assert!(
        !rendered.contains(server_message),
        "error exposed the server message"
    );
    assert!(error.source().is_none(), "error exposed a driver source");
    assert_eq!(
        open_runtime(&mut runtime, &format!("{schema}_missing"), None),
        Err(RuntimeOpenError::SchemaMissing)
    );
    assert_eq!(
        open_runtime(&mut runtime, "invalid.schema", None),
        Err(RuntimeOpenError::InvalidSchemaName)
    );
    let row = runtime
        .query_one(
            "SELECT pg_catalog.current_setting('search_path'), \
                    pg_catalog.current_setting('quote_all_identifiers')",
            &[],
        )
        .map_err(safe("read runtime session options"))?;
    assert_eq!(
        row.try_get::<_, &str>(0)
            .map_err(safe("read search path"))?,
        schema.as_str()
    );
    assert_eq!(
        row.try_get::<_, &str>(1)
            .map_err(safe("read quote option"))?,
        "on"
    );
    Ok(())
}

#[test]
fn a_connection_without_workspace_context_finds_no_table() -> TestResult {
    let workspace = migrated()?;
    let mut runtime = workspace.runtime()?;
    for table in PORTED {
        let result = runtime.query(&format!("SELECT 1 FROM {table}"), &[]);
        assert!(
            sqlstate(result).as_deref() == Some(UNDEFINED_TABLE),
            "an unqualified table name resolved without a workspace"
        );
    }
    Ok(())
}

#[test]
fn agent_names_fold_ascii_case_only_on_both_backends() -> TestResult {
    const NAMES: [(&str, &str, u8); 4] = [
        ("a1", "Bob", 1),
        ("a3", "Émile", 3),
        ("a4", "émile", 4),
        ("a5", "alice", 5),
    ];
    let workspace = migrated()?;
    let mut runtime = workspace.runtime()?;
    let schema = &workspace.schema;
    for (id, name, token) in NAMES {
        runtime
            .execute(&insert_agent(schema, id, name, token), &[])
            .map_err(safe("insert an agent"))?;
    }
    let folded = runtime.execute(&insert_agent(schema, "a2", "bob", 2), &[]);
    assert!(
        sqlstate(folded).as_deref() == Some(UNIQUE_VIOLATION),
        "PostgreSQL accepted a name that differs only in ASCII case"
    );
    let postgres_order: Vec<String> = runtime
        .query(
            &format!("SELECT name FROM {schema}.agents ORDER BY lower(name COLLATE \"C\"), id"),
            &[],
        )
        .map_err(safe("read the name order"))?
        .iter()
        .map(|row| row.get(0))
        .collect();

    let (sqlite, _directory) = live_sqlite()?;
    let insert = "INSERT INTO agents (id, name, token_sha256, kind, state, created_at, data) \
                  VALUES (?1, ?2, ?3, 'agent', 'active', 1, '{}')";
    for (id, name, token) in NAMES {
        sqlite.execute(insert, rusqlite::params![id, name, vec![token; 32]])?;
    }
    let folded = sqlite.execute(insert, rusqlite::params!["a2", "bob", vec![2_u8; 32]]);
    assert!(
        matches!(&folded, Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation),
        "SQLite accepted a name that differs only in ASCII case"
    );
    let mut statement = sqlite
        .prepare("SELECT name FROM agents WHERE id IN ('a1','a3','a4','a5') ORDER BY name, id")?;
    let sqlite_order = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        postgres_order == sqlite_order,
        "the agent name order differs between the backends"
    );
    Ok(())
}

#[test]
fn board_catalog_names_fold_ascii_case_only_on_both_backends() -> TestResult {
    const INSERT_BOARD: &str = "INSERT INTO boards \
        (id, slug, name, description, instructions, instructions_version, version, \
         created_by, created_at, updated_at, data) \
        VALUES ($1, $2, 'Board', '', '', 1, 1, 'catalog_agent', 1, 1, '{}')";
    const INSERT_AGENT: &str = "INSERT INTO agents \
        (id, name, token_sha256, kind, state, created_at, data) \
        VALUES ('catalog_agent', 'Catalog Agent', $1, 'agent', 'active', 1, '{}')";
    let workspace = Workspace::new()?;
    let mut postgres = workspace.migrator()?;
    migrate(&workspace.migrator_config(), NoTls, &workspace.schema)?;
    postgres
        .batch_execute(&format!(
            "SET search_path TO {}, pg_catalog",
            workspace.schema
        ))
        .map_err(safe("set the catalog search path"))?;
    let (sqlite, _directory) = live_sqlite()?;
    sqlite
        .execute_batch("PRAGMA foreign_keys = ON")
        .map_err(|_| "enable SQLite foreign keys")?;
    let digest = vec![1_u8; 32];
    postgres
        .execute(INSERT_AGENT, &[&digest])
        .map_err(safe("insert a PostgreSQL catalog agent"))?;
    sqlite
        .execute(INSERT_AGENT, [&digest])
        .map_err(|_| "insert a SQLite catalog agent")?;

    let ids = ["b1", "b2", "b3", "b4"];
    for (insert, ids, names) in [
        (
            INSERT_BOARD,
            ids,
            ["Capital", "capital", "Équipe", "équipe"],
        ),
        (
            "INSERT INTO board_aliases (board_id, slug) VALUES ($1, $2)",
            ["b1"; 4],
            ["Old", "old", "Époque", "époque"],
        ),
        (
            "INSERT INTO statuses (id, name, board_id, kind, category, position, data) \
             VALUES ($1, $2, 'b1', 'task', 'todo', 1, '{}')",
            ids,
            ["Ready", "ready", "État", "état"],
        ),
    ] {
        for ((id, name), duplicate) in ids.into_iter().zip(names).zip([false, true, false, false]) {
            let postgres_result = postgres.execute(insert, &[&id, &name]);
            let sqlite_result = sqlite.execute(insert, [id, name]);
            if duplicate {
                assert!(
                    sqlstate(postgres_result).as_deref() == Some(UNIQUE_VIOLATION),
                    "PostgreSQL did not reject an ASCII case duplicate"
                );
                assert!(
                    matches!(sqlite_result, Err(rusqlite::Error::SqliteFailure(error, _))
                        if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                            || error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY),
                    "SQLite did not reject an ASCII case duplicate"
                );
            } else {
                postgres_result.map_err(safe("insert a distinct PostgreSQL catalog entry"))?;
                sqlite_result.map_err(|_| "insert a distinct SQLite catalog entry")?;
            }
        }
    }
    Ok(())
}

// Live parity. The SQLite side comes from a store that its own migrations
// built, so a SQLite change to a ported table fails this test until a
// PostgreSQL migration follows. Both backends state each table as the same
// one-line facts: the columns in order (name, type, null rule, default,
// identity, collation), the primary key, the foreign keys (with actions and
// deferral), the indexes (name or constraint, uniqueness, key order and collation,
// predicate), the checks and the trigger names, events and update columns.

/// `(SQLite, PostgreSQL)` text pairs, after [`norm`], that state the same
/// rule in each dialect. Both sides are read live, so a change on either side
/// still fails.
const EQUIVALENT: &[(&str, &str)] = &[
    ("length(token_sha256)=32", "octet_length(token_sha256)=32"),
    (
        "surfaceisnullorsurfacein('cli','web','mcp','hook','api')",
        "surfaceisnullorsurface=any(array['cli','web','mcp','hook','api'])",
    ),
    ("redactedin(0,1)", "redacted=any(array[0,1])"),
    (
        "lanein('immediate','digest')",
        "lane=any(array['immediate','digest'])",
    ),
    (
        "statein('pending','retrying','in_flight')",
        "state=any(array['pending','retrying','in_flight'])",
    ),
    (
        "json_extract(data,'$.data.message.ref.item')",
        "data::jsonb#>>'{data,message,ref,item}'",
    ),
    (
        "rolein('admin','member')",
        "role=any(array['admin','member'])",
    ),
    (
        "levelin('new','all','none')",
        "level=any(array['new','all','none'])",
    ),
    (
        "kindin('task','project')",
        "kind=any(array['task','project'])",
    ),
    (
        "kindin('duplicates','related')",
        "kind=any(array['duplicates','related'])",
    ),
    (
        "source_kindin('title','description','comment')",
        "source_kind=any(array['title','description','comment'])",
    ),
    (
        "source_kindin('title','description')",
        "source_kind=any(array['title','description'])",
    ),
    (
        "numberbetween1and2147483647",
        "number>=1andnumber<=2147483647",
    ),
    (
        "estimateisnullorestimatebetween0and64",
        "estimateisnullorestimate>=0andestimate<=64",
    ),
    (
        "dueisnullor(length(due)=10anddate(due)isdueanddue>='1970-01-01')",
        "dueisnullordue~'^[0-9]{4}-[0-9]{2}-[0-9]{2}$'anddue>='1970-01-01'andpg_input_is_valid(due,'pg_catalog.date')",
    ),
    (
        "coalesce(owner_active_at,9223372036854775807)",
        "coalesce(owner_active_at,'9223372036854775807')",
    ),
    (
        "kind='task'or(project_idisnullandparent_idisnull)",
        "kind='task'orproject_idisnullandparent_idisnull",
    ),
    (
        "statein('active','cleared','answered','withdrawn','forced','replaced')",
        "state=any(array['active','cleared','answered','withdrawn','forced','replaced'])",
    ),
    ("target_expiredin(0,1)", "target_expired=any(array[0,1])"),
    ("state!='active'", "state<>'active'"),
];

/// One table as sorted fact lines, by kind (columns keep their order).
type Facts = BTreeMap<&'static str, Vec<String>>;

/// The fact kinds. A parity failure names only these, never a fact value.
const FACT_KINDS: [&str; 6] = [
    "columns",
    "primary key",
    "foreign keys",
    "indexes",
    "checks",
    "triggers",
];

/// The fact kinds that differ, as fixed text.
fn differing_kinds(actual: &Facts, expected: &Facts) -> String {
    let mut kinds: Vec<&str> = FACT_KINDS
        .into_iter()
        .filter(|kind| actual.get(kind) != expected.get(kind))
        .collect();
    if actual
        .keys()
        .chain(expected.keys())
        .any(|kind| !FACT_KINDS.contains(kind))
    {
        kinds.push("an unexpected fact kind");
    }
    kinds.join(", ")
}

fn scalar_literal(token: &str) -> bool {
    token.starts_with('\'') || token.as_bytes().first().is_some_and(u8::is_ascii_digit)
}

fn cast_follows_literal(tokens: &[&str]) -> bool {
    if let [prefix @ .., "(", value, ")"] = tokens {
        return scalar_literal(value)
            && prefix
                .last()
                .is_none_or(|&token| matches!(token, "(" | "[" | "," | "=" | "<" | ">"));
    }
    let Some((&last, before)) = tokens.split_last() else {
        return false;
    };
    if last != "]" {
        return scalar_literal(last);
    }
    let Some(open) = before.iter().rposition(|&token| token == "[") else {
        return false;
    };
    open > 0
        && before[open - 1].eq_ignore_ascii_case("ARRAY")
        && before[open + 1..]
            .iter()
            .all(|token| *token == "," || scalar_literal(token))
}

fn group_end(tokens: &[&str]) -> Option<usize> {
    if tokens.first() != Some(&"(") {
        return None;
    }
    let mut depth = 0;
    tokens.iter().position(|token| {
        match *token {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => (),
        }
        depth == 0
    })
}

fn atomic_comparison(tokens: &[&str]) -> bool {
    let atom = |token: &str| {
        scalar_literal(token)
            || token.starts_with('"')
            || token.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    match tokens {
        [left, "=" | "<" | ">", right] => atom(left) && atom(right),
        [left, "=", any, "(", array, "[", entries @ .., "]", ")"] => {
            atom(left)
                && any.eq_ignore_ascii_case("ANY")
                && array.eq_ignore_ascii_case("ARRAY")
                && entries
                    .iter()
                    .all(|entry| *entry == "," || scalar_literal(entry))
        }
        [left, is, null] | [left, is, _, null]
            if is.eq_ignore_ascii_case("IS") && null.eq_ignore_ascii_case("NULL") =>
        {
            atom(left) && (tokens.len() == 3 || tokens[2].eq_ignore_ascii_case("NOT"))
        }
        _ => false,
    }
}

/// Lowercase SQL syntax without literal casts, white space or identifier
/// quotes. Keep grouping that can change the meaning of an expression.
fn norm(text: &str) -> String {
    let mut tokens: Vec<_> = ddl_tokens(text, false).map(|(_, token)| token).collect();
    let mut at = 0;
    while at < tokens.len() {
        if let [":", ":", kind, rest @ ..] = &tokens[at..]
            && kind
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && cast_follows_literal(&tokens[..at])
        {
            let length = if rest.starts_with(&["[", "]"]) { 5 } else { 3 };
            drop(tokens.drain(at..at + length));
            if let [.., "(", _, ")"] = &tokens[..at] {
                tokens.remove(at - 1);
                tokens.remove(at - 3);
                at -= 2;
            }
            continue;
        }
        at += 1;
    }
    while group_end(&tokens).is_some_and(|close| close + 1 == tokens.len()) {
        tokens.pop();
        tokens.remove(0);
    }
    let boolean_boundary = |token: &str| {
        matches!(token, "(" | ")")
            || token.eq_ignore_ascii_case("AND")
            || token.eq_ignore_ascii_case("OR")
    };
    let mut at = 0;
    while at < tokens.len() {
        if let Some(close) = group_end(&tokens[at..]).map(|close| at + close)
            && (at == 0 || boolean_boundary(tokens[at - 1]))
        {
            let body = &tokens[at + 1..close];
            if group_end(body).is_some_and(|end| end + 1 == body.len()) {
                tokens.remove(close - 1);
                tokens.remove(at + 1);
                continue;
            }
            if tokens
                .get(close + 1)
                .is_none_or(|&next| boolean_boundary(next))
                && atomic_comparison(body)
            {
                tokens.remove(close);
                tokens.remove(at);
                continue;
            }
        }
        at += 1;
    }
    let mut out = String::new();
    for token in tokens {
        match token {
            _ if token.starts_with('\'') => out.push_str(token),
            _ => {
                out.extend(
                    token
                        .chars()
                        .filter(|&character| character != '"')
                        .flat_map(char::to_lowercase),
                );
            }
        }
    }
    out
}

/// `text` after [`norm`], in its SQLite form when [`EQUIVALENT`] names it.
fn as_sqlite(text: &str) -> String {
    let text = norm(text);
    EQUIVALENT
        .iter()
        .find(|(_, postgres)| *postgres == text)
        .map_or(text, |(sqlite, _)| (*sqlite).to_owned())
}

fn sorted(mut lines: Vec<String>) -> Vec<String> {
    lines.sort();
    lines
}

const SQLITE_AUTOINCREMENT: &str =
    " increment=1 min=1 max=9223372036854775807 cycle=false cache=1 start=1";

fn column_line(
    name: &str,
    kind: &str,
    nullness: &str,
    default: &str,
    identity: &str,
    collation: &str,
    sequence: &str,
) -> String {
    let default = as_sqlite(default);
    format!(
        "{name} {kind} {nullness} default={default} identity={identity} collation={collation}{sequence}"
    )
}

fn postgres_column(row: &[String]) -> Result<String, &'static str> {
    if !row[7].is_empty() {
        return Err("unsupported PostgreSQL generated column");
    }
    let identity = match row[4].as_str() {
        "" => "none",
        "a" => "always",
        "d" => "by default",
        _ => return Err("unmapped PostgreSQL identity mode"),
    };
    if identity != "none" && row[6].is_empty() {
        return Err("PostgreSQL identity column has no backing sequence");
    }
    Ok(column_line(
        &row[0], &row[1], &row[2], &row[3], identity, &row[5], &row[6],
    ))
}

fn foreign_key_line(key: &[String], deferrable: bool, deferred: bool) -> String {
    format!(
        "{} deferrable={deferrable} initially_deferred={deferred}",
        key.join(" ")
    )
}

fn postgres_foreign_key(row: &[String]) -> String {
    foreign_key_line(&row[..5], row[5] == "true", row[6] == "true")
}

/// Normalize the expression and keep its order and effective collation.
fn index_key(text: &str, collation: &str, nulls: &str) -> String {
    let (base, order) = text
        .strip_suffix(" desc")
        .map_or((text, ""), |base| (base, " desc"));
    format!(
        "{}{order} collation={collation} nulls={nulls}",
        as_sqlite(base)
    )
}

fn index_line(label: &str, method: &str, unique: bool, keys: &[String], predicate: &str) -> String {
    let (keys, predicate) = (keys.join(","), as_sqlite(predicate));
    format!("{label} method={method} unique={unique} keys={keys} where={predicate}")
}

/// A SQLite store in a temporary folder, built by its own migrations, and a
/// plain connection to its file. The connection closes before the folder.
fn live_sqlite() -> Result<(rusqlite::Connection, tempfile::TempDir), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("board.db");
    drop(board_store_sqlite::SqliteStore::open(&path)?);
    Ok((rusqlite::Connection::open(&path)?, directory))
}

/// The rows of a SQLite query with one argument. Every column must be text.
fn sqlite_rows(
    db: &rusqlite::Connection,
    sql: &str,
    arg: &str,
) -> rusqlite::Result<Vec<Vec<String>>> {
    let mut statement = db.prepare(sql)?;
    let width = statement.column_count();
    let rows = statement.query_map([arg], |row| {
        (0..width)
            .map(|at| row.get::<_, String>(at))
            .collect::<rusqlite::Result<Vec<_>>>()
    })?;
    rows.collect()
}

/// The rows of a catalog query on relation `relation`. Every column must be
/// text.
fn postgres_rows(
    client: &mut Client,
    sql: &str,
    relation: u32,
) -> Result<Vec<Vec<String>>, String> {
    let rows = client
        .query(sql, &[&relation])
        .map_err(safe("read the catalog"))?;
    rows.iter()
        .map(|row| {
            (0..row.len())
                .map(|at| {
                    row.try_get::<_, String>(at)
                        .map_err(safe("read a catalog value"))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .collect()
}

/// The bodies of the `CHECK (...)` clauses of a SQLite table.
fn sqlite_checks(clauses: &[Vec<&str>]) -> Vec<String> {
    let mut checks = Vec::new();
    for clause in clauses {
        let mut tokens = clause.iter().copied().peekable();
        let mut depth = 0;
        while let Some(token) = tokens.next() {
            match token {
                "(" => depth += 1,
                ")" => depth -= 1,
                token if depth == 0 && token.eq_ignore_ascii_case("CHECK") => {
                    if tokens.next_if_eq(&"(").is_none() {
                        continue;
                    }
                    let mut body = String::new();
                    depth = 1;
                    for token in tokens.by_ref() {
                        match token {
                            "(" => depth += 1,
                            ")" => depth -= 1,
                            _ => (),
                        }
                        if depth == 0 {
                            checks.push(as_sqlite(&body));
                            break;
                        }
                        body.push_str(token);
                        body.push(' ');
                    }
                }
                _ => (),
            }
        }
    }
    sorted(checks)
}

/// Tokens and byte offsets of SQLite DDL, excluding comments and white space.
fn sqlite_ddl_tokens(sql: &str) -> impl Iterator<Item = (usize, &str)> {
    ddl_tokens(sql, true)
}

fn trigger_header(sql: &str, bracket_identifiers: bool) -> Result<String, &'static str> {
    let mut tokens = ddl_tokens(sql, bracket_identifiers).map(|(_, token)| token);
    let header: Vec<_> = tokens
        .by_ref()
        .take_while(|token| !token.eq_ignore_ascii_case("ON"))
        .filter(|&token| token != ",")
        .collect();
    if tokens.next().is_none() {
        return Err("trigger definition has no target table");
    }
    Ok(header.join(" ").to_ascii_lowercase())
}

fn ddl_tokens(mut sql: &str, bracket_identifiers: bool) -> impl Iterator<Item = (usize, &str)> {
    let length = sql.len();
    std::iter::from_fn(move || {
        loop {
            sql = sql.trim_start();
            if let Some(comment) = sql.strip_prefix("--") {
                sql = comment.split_once('\n').map_or("", |(_, rest)| rest);
                continue;
            }
            if let Some(comment) = sql.strip_prefix("/*") {
                sql = comment.split_once("*/")?.1;
                continue;
            }
            let word =
                |character: char| character.is_alphanumeric() || matches!(character, '_' | '$');
            let head = sql.chars().next()?;
            let end = match head {
                '\'' | '"' | '`' => {
                    let mut inside = &sql[1..];
                    loop {
                        let (_, rest) = inside.split_once(head)?;
                        if let Some(escaped) = rest.strip_prefix(head) {
                            inside = escaped;
                        } else {
                            break sql.len() - rest.len();
                        }
                    }
                }
                '[' if bracket_identifiers => sql.find(']')? + 1,
                _ if word(head) => sql.find(|character| !word(character)).unwrap_or(sql.len()),
                _ => head.len_utf8(),
            };
            let start = length - sql.len();
            let (token, rest) = sql.split_at(end);
            sql = rest;
            return Some((start, token));
        }
    })
}

fn sqlite_index_parts(sql: &str, partial: bool) -> Result<(&str, String), &'static str> {
    if sql.is_empty() && !partial {
        return Ok(("", String::new()));
    }
    let mut tokens = sqlite_ddl_tokens(sql).skip_while(|&(_, token)| token != "(");
    let (open, _) = tokens.next().ok_or("SQLite index has no key list")?;
    let mut depth = 1;
    let (close, _) = tokens
        .by_ref()
        .find(|&(_, token)| {
            match token {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => (),
            }
            depth == 0
        })
        .ok_or("SQLite index has an unclosed key list")?;
    let predicate: String = if tokens
        .next()
        .is_some_and(|(_, token)| token.eq_ignore_ascii_case("WHERE"))
    {
        tokens
            .map(|(_, token)| token)
            .take_while(|&token| token != ";")
            .collect()
    } else {
        String::new()
    };
    if partial && predicate.is_empty() {
        return Err("SQLite partial index has no predicate");
    }
    Ok((&sql[open + 1..close], predicate))
}

/// Split a table declaration at commas outside expressions and quoted tokens.
fn sqlite_table_clauses(sql: &str) -> Option<Vec<Vec<&str>>> {
    let tokens = sqlite_ddl_tokens(sql)
        .map(|(_, token)| token)
        .skip_while(|&token| token != "(")
        .skip(1);
    let mut clauses = Vec::new();
    let mut words = Vec::new();
    let mut depth = 0;
    for token in tokens {
        match token {
            "," | ")" if depth == 0 => {
                clauses.push(std::mem::take(&mut words));
                if token == ")" {
                    return Some(clauses);
                }
            }
            _ => {
                match token {
                    "(" => depth += 1,
                    ")" => depth -= 1,
                    _ => (),
                }
                words.push(token);
            }
        }
    }
    None
}

fn sqlite_top_level<'sql>(tokens: &[&'sql str]) -> impl Iterator<Item = &'sql str> {
    let mut depth = 0;
    tokens.iter().copied().filter(move |token| match *token {
        "(" => {
            depth += 1;
            false
        }
        ")" => {
            depth -= 1;
            false
        }
        _ => depth == 0,
    })
}

fn sqlite_identifier(token: &str) -> &str {
    token.trim_matches(['"', '`', '[', ']', '\''])
}

/// SQLite lists FKs in reverse declaration order. Match by source columns
/// first, and use that order when more than one FK has the same source columns.
fn sqlite_foreign_keys(
    clauses: &[Vec<&str>],
    rows: &[Vec<String>],
) -> Result<Vec<String>, &'static str> {
    let mut modes = BTreeMap::<_, Vec<_>>::new();
    for clause in clauses {
        let [first, rest @ ..] = clause.as_slice() else {
            return Err("empty SQLite table clause");
        };
        let constraint = if first.eq_ignore_ascii_case("CONSTRAINT") {
            rest.get(1..).ok_or("invalid SQLite named constraint")?
        } else {
            clause
        };
        let top: Vec<_> = sqlite_top_level(constraint).collect();
        for reference in top
            .split(|token| token.eq_ignore_ascii_case("REFERENCES"))
            .skip(1)
        {
            let columns = if constraint[0].eq_ignore_ascii_case("FOREIGN") {
                constraint
                    .get(3..)
                    .ok_or("invalid SQLite foreign key columns")?
                    .iter()
                    .take_while(|&&token| token != ")")
                    .filter(|&&token| token != ",")
                    .map(|token| sqlite_identifier(token).to_ascii_lowercase())
                    .collect::<Vec<_>>()
                    .join(",")
            } else {
                sqlite_identifier(first).to_ascii_lowercase()
            };
            let deferrable = reference
                .iter()
                .position(|token| token.eq_ignore_ascii_case("DEFERRABLE"))
                .is_some_and(|at| at == 0 || !reference[at - 1].eq_ignore_ascii_case("NOT"));
            let deferred = deferrable
                && reference.windows(2).any(|pair| {
                    pair[0].eq_ignore_ascii_case("INITIALLY")
                        && pair[1].eq_ignore_ascii_case("DEFERRED")
                });
            modes
                .entry(columns)
                .or_default()
                .push((deferrable, deferred));
        }
    }
    let mut keys = Vec::new();
    for row in rows {
        let (deferrable, deferred) = modes
            .get_mut(&row[0].to_ascii_lowercase())
            .and_then(Vec::pop)
            .ok_or("missing SQLite foreign key declaration")?;
        keys.push(foreign_key_line(row, deferrable, deferred));
    }
    if modes.values().any(|mode| !mode.is_empty()) {
        return Err("unmatched SQLite foreign key declaration");
    }
    Ok(sorted(keys))
}

/// The SQLite facts of `table`, and the names of its named indexes.
/// PostgreSQL assigns `events.seq` in the writer to avoid gaps on rollback.
fn ported_nocase(table: &str, column: &str) -> bool {
    matches!(
        (table, column),
        ("agents" | "statuses", "name") | ("boards" | "board_aliases", "slug")
    )
}

fn sqlite_facts(
    db: &rusqlite::Connection,
    table: &str,
) -> Result<(Facts, BTreeSet<String>), Box<dyn Error>> {
    let sql: String = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    let clauses = sqlite_table_clauses(&sql).ok_or("invalid SQLite table declaration")?;
    let declarations: BTreeMap<_, _> = clauses
        .iter()
        .filter_map(|clause| clause.split_first())
        .map(|(name, tokens)| (sqlite_identifier(name).to_ascii_lowercase(), tokens))
        .collect();
    let mut facts = Facts::new();

    let column_rows = sqlite_rows(
        db,
        "SELECT name, upper(type), \
                CASE WHEN \"notnull\" OR pk > 0 THEN 'not null' ELSE 'null' END, \
                coalesce(dflt_value, ''), CAST(hidden AS TEXT) \
         FROM pragma_table_xinfo(?1) ORDER BY cid",
        table,
    )?;
    if column_rows
        .iter()
        .any(|row| matches!(row[4].as_str(), "2" | "3"))
    {
        return Err("unsupported SQLite generated column".into());
    }
    if column_rows.iter().any(|row| row[4] != "0") {
        return Err("unsupported SQLite hidden column".into());
    }
    let mut columns = Vec::new();
    let mut text_columns = BTreeSet::new();
    let mut nullable_columns = BTreeSet::new();
    for row in &column_rows {
        if row[2] == "null" {
            nullable_columns.insert(row[0].as_str());
        }
        let kind = match (table, row[0].as_str(), row[1].as_str()) {
            // Store the UTF-8 bytes because PostgreSQL text cannot hold NUL bytes.
            ("agents", "harness_ref", "TEXT") => "bytea",
            ("agents", "harness_ref", _) => return Err("expected SQLite harness_ref TEXT".into()),
            (_, _, "TEXT") => "text",
            (_, _, "INTEGER") => "bigint",
            (_, _, "BLOB") => "bytea",
            _ => return Err("unmapped SQLite column type".into()),
        };
        if kind == "text" {
            text_columns.insert(row[0].as_str());
        }
        let tokens = declarations
            .get(&row[0].to_ascii_lowercase())
            .ok_or("missing SQLite column declaration")?;
        let tokens: Vec<_> = sqlite_top_level(tokens).collect();
        let declared = tokens
            .windows(2)
            .rfind(|pair| pair[0].eq_ignore_ascii_case("COLLATE"))
            .map_or("BINARY", |pair| pair[1]);
        let declared = sqlite_identifier(declared).to_ascii_uppercase();
        let collation = match (table, row[0].as_str(), row[1].as_str(), declared.as_str()) {
            (table, column, "TEXT", declared) if ported_nocase(table, column) => {
                if declared == "NOCASE" { "C" } else { declared }
            }
            ("agents", "harness_ref", "TEXT", "BINARY") => "",
            (_, _, "TEXT", "BINARY") => "C",
            (_, _, _, "BINARY") => "",
            (_, _, _, other) => other,
        };
        // SQLite lets a non-integer primary key hold NULL. PostgreSQL does
        // not, and the store never writes one.
        let autoincrement = tokens
            .iter()
            .any(|token| token.eq_ignore_ascii_case("AUTOINCREMENT"));
        let identity = match (table, row[0].as_str(), autoincrement) {
            ("events", "seq", true) => "none",
            ("events", "seq", false) => return Err("SQLite events.seq lacks AUTOINCREMENT".into()),
            (_, _, true) => "always",
            (_, _, false) => "none",
        };
        let sequence = if identity == "always" {
            SQLITE_AUTOINCREMENT
        } else {
            ""
        };
        columns.push(column_line(
            &row[0], kind, &row[2], &row[3], identity, collation, sequence,
        ));
    }
    facts.insert("columns", columns);

    let primary = "SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk";
    facts.insert(
        "primary key",
        vec![sqlite_rows(db, primary, table)?.concat().join(",")],
    );

    let keys = sqlite_rows(
        db,
        "SELECT group_concat(\"from\", ','), \"table\", coalesce(group_concat(\"to\", ','), ''), \
                on_update, on_delete \
         FROM (SELECT * FROM pragma_foreign_key_list(?1) ORDER BY id, seq) GROUP BY id ORDER BY id",
        table,
    )?;
    facts.insert("foreign keys", sqlite_foreign_keys(&clauses, &keys)?);

    let mut named = BTreeSet::new();
    let mut indexes = Vec::new();
    for row in sqlite_rows(
        db,
        "SELECT il.name, CAST(il.\"unique\" AS TEXT), il.origin, coalesce(m.sql, ''), \
                CAST(il.partial AS TEXT) \
         FROM pragma_index_list(?1) AS il \
         LEFT JOIN sqlite_master AS m ON m.type = 'index' AND m.name = il.name",
        table,
    )? {
        let (name, index_sql) = (&row[0], &row[3]);
        let (_, predicate) = sqlite_index_parts(index_sql, row[4] == "1")?;
        let expressions = sqlite_table_clauses(index_sql);
        let rows = sqlite_rows(
            db,
            "SELECT CAST(cid AS TEXT), coalesce(name, ''), CAST(\"desc\" AS TEXT), \
                    coalesce(coll, '') \
             FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno",
            name,
        )?;
        // PostgreSQL keeps the raw primary key and enforces NOCASE in a second index.
        if row[2] == "pk" && !rows.iter().any(|key| key[3] == "NOCASE") {
            continue;
        }
        let mut keys = Vec::new();
        for (position, key) in rows.iter().enumerate() {
            let expression = key[0] == "-2";
            let folded = key[3] == "NOCASE"
                && (ported_nocase(table, &key[1])
                    || (table, key[1].as_str()) == ("items", "title"));
            let (base, collation) = match (expression, key[1].as_str(), key[3].as_str()) {
                (true, _, collation) => {
                    let tokens = expressions
                        .as_ref()
                        .and_then(|keys| keys.get(position))
                        .ok_or("missing SQLite expression index key")?;
                    let collation = match (table, collation) {
                        ("items", "BINARY") => "",
                        (_, "BINARY") => "C",
                        (_, other) => other,
                    };
                    (tokens.join(" "), collation)
                }
                (_, name, _) if folded => (format!("lower({name} COLLATE \"C\")"), "C"),
                (_, name, "BINARY") if text_columns.contains(name) => (name.to_owned(), "C"),
                (_, name, "BINARY") => (name.to_owned(), ""),
                (_, name, collation) => (name.to_owned(), collation),
            };
            let descending = key[2] == "1";
            let order = if descending { " desc" } else { "" };
            let nulls = if expression || folded || nullable_columns.contains(key[1].as_str()) {
                if descending { "last" } else { "first" }
            } else {
                ""
            };
            keys.push(index_key(&format!("{base}{order}"), collation, nulls));
        }
        let label = if row[2] == "c" {
            named.insert(name.clone());
            name.as_str()
        } else {
            "(constraint)"
        };
        indexes.push(index_line(label, "btree", row[1] == "1", &keys, &predicate));
    }
    facts.insert("indexes", sorted(indexes));

    facts.insert("checks", sqlite_checks(&clauses));
    let triggers = "SELECT sql FROM sqlite_master \
                    WHERE type = 'trigger' AND tbl_name = ?1";
    let triggers = sqlite_rows(db, triggers, table)?
        .concat()
        .iter()
        .map(|sql| trigger_header(sql, true))
        .collect::<Result<_, _>>()?;
    facts.insert("triggers", sorted(triggers));
    Ok((facts, named))
}

/// The PostgreSQL facts of `table` in `schema`. An index whose name is not
/// in `named` stands for an unnamed SQLite constraint index.
fn postgres_facts(
    client: &mut Client,
    schema: &str,
    table: &str,
    named: &BTreeSet<String>,
) -> Result<Facts, Box<dyn Error>> {
    let relation: u32 = client
        .query_one(
            "SELECT c.oid FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2",
            &[&schema, &table],
        )
        .map_err(safe("find the table"))?
        .try_get(0)
        .map_err(safe("read the table id"))?;
    let mut facts = Facts::new();

    let columns = postgres_rows(
        client,
        "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), \
                CASE WHEN a.attnotnull THEN 'not null' ELSE 'null' END, \
                coalesce(pg_catalog.pg_get_expr(d.adbin, d.adrelid, true), ''), \
                a.attidentity::text, \
                coalesce(CASE WHEN cn.nspname = 'pg_catalog' THEN co.collname::text \
                         ELSE cn.nspname::text || '.' || co.collname::text END, ''), \
                coalesce(' increment=' || s.seqincrement || ' min=' || s.seqmin || \
                         ' max=' || s.seqmax || ' cycle=' || s.seqcycle::text || \
                         ' cache=' || s.seqcache || ' start=' || s.seqstart, ''), a.attgenerated::text \
         FROM pg_catalog.pg_attribute a \
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
         LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace \
         LEFT JOIN (pg_catalog.pg_depend dep \
                    JOIN pg_catalog.pg_sequence s ON s.seqrelid = dep.objid) \
           ON a.attidentity <> '' AND dep.deptype = 'i' \
          AND dep.classid = 'pg_catalog.pg_class'::pg_catalog.regclass AND dep.objsubid = 0 \
          AND dep.refclassid = 'pg_catalog.pg_class'::pg_catalog.regclass \
          AND dep.refobjid = a.attrelid AND dep.refobjsubid = a.attnum \
         WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        relation,
    )?;
    let columns = columns
        .iter()
        .map(|row| postgres_column(row))
        .collect::<Result<Vec<_>, _>>()?;
    facts.insert("columns", columns);

    let primary = postgres_rows(
        client,
        "SELECT a.attname::text FROM pg_catalog.pg_index i \
         CROSS JOIN LATERAL pg_catalog.unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = $1 AND i.indisprimary ORDER BY k.ord",
        relation,
    )?;
    facts.insert("primary key", vec![primary.concat().join(",")]);
    let unique_constraints = postgres_rows(
        client,
        "SELECT condeferrable::text, condeferred::text FROM pg_catalog.pg_constraint \
         WHERE conrelid = $1 AND contype IN ('u', 'p')",
        relation,
    )?;
    if unique_constraints
        .iter()
        .any(|row| row[0] != "false" || row[1] != "false")
    {
        return Err("unsupported PostgreSQL deferrable unique or primary key constraint".into());
    }

    let keys = postgres_rows(
        client,
        "WITH action(code, name) AS (VALUES ('a'::\"char\", 'NO ACTION'), ('r', 'RESTRICT'), \
                 ('c', 'CASCADE'), ('n', 'SET NULL'), ('d', 'SET DEFAULT')) \
         SELECT pg_catalog.array_to_string(ARRAY(SELECT a.attname::text \
                    FROM pg_catalog.unnest(c.conkey) WITH ORDINALITY AS k(n, ord) \
                    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n \
                    ORDER BY k.ord), ','), \
                t.relname::text, \
                pg_catalog.array_to_string(ARRAY(SELECT a.attname::text \
                    FROM pg_catalog.unnest(c.confkey) WITH ORDINALITY AS k(n, ord) \
                    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n \
                    ORDER BY k.ord), ','), \
                coalesce((SELECT name FROM action WHERE code = c.confupdtype), 'unknown'), \
                coalesce((SELECT name FROM action WHERE code = c.confdeltype), 'unknown'), \
                c.condeferrable::text, c.condeferred::text, tn.nspname::text, c.convalidated::text \
         FROM pg_catalog.pg_constraint c JOIN pg_catalog.pg_class t ON t.oid = c.confrelid \
         JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
         WHERE c.conrelid = $1 AND c.contype = 'f'",
        relation,
    )?;
    if keys.iter().any(|row| row[7] != schema) {
        return Err("PostgreSQL foreign key references another schema".into());
    }
    if keys.iter().any(|row| row[8] != "true") {
        return Err("unsupported PostgreSQL unvalidated foreign key".into());
    }
    facts.insert(
        "foreign keys",
        sorted(keys.iter().map(|row| postgres_foreign_key(row)).collect()),
    );

    let indexes = postgres_rows(
        client,
        "SELECT c.relname::text, i.indisunique::text, \
                coalesce(pg_catalog.pg_get_expr(i.indpred, i.indrelid, true), ''), \
                pg_catalog.array_to_string(ARRAY( \
                    SELECT coalesce(a.attname::text, pg_catalog.pg_get_indexdef(i.indexrelid, k, true)) \
                           || CASE WHEN (i.indoption[k - 1] & 1) = 1 THEN ' desc' ELSE '' END \
                           || pg_catalog.chr(9) \
                           || coalesce(CASE WHEN cn.nspname = 'pg_catalog' THEN co.collname::text \
                                       ELSE cn.nspname::text || '.' || co.collname::text END, '') \
                           || pg_catalog.chr(9) \
                           || CASE WHEN a.attnotnull THEN '' \
                                   WHEN (i.indoption[k - 1] & 2) = 2 THEN 'first' ELSE 'last' END \
                    FROM pg_catalog.generate_series(1, i.indnkeyatts) AS k \
                    LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid \
                         AND a.attnum = i.indkey[k - 1] AND a.attnum <> 0 \
                    LEFT JOIN pg_catalog.unnest(i.indcollation::oid[]) WITH ORDINALITY AS ic(oid, ord) \
                         ON ic.ord = k \
                    LEFT JOIN pg_catalog.pg_collation co ON co.oid = ic.oid \
                    LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace \
                    ORDER BY k), '|'), am.amname::text \
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid \
         JOIN pg_catalog.pg_am am ON am.oid = c.relam \
         WHERE i.indrelid = $1 AND NOT i.indisprimary",
        relation,
    )?;
    let indexes = indexes.iter().map(|row| {
        let label = if named.contains(&row[0]) {
            row[0].as_str()
        } else {
            "(constraint)"
        };
        let keys = row[3]
            .split('|')
            .map(|key| {
                let (key, nulls) = key
                    .rsplit_once('\t')
                    .ok_or("missing index NULL placement")?;
                let (text, collation) = key.rsplit_once('\t').ok_or("missing index collation")?;
                Ok::<_, &'static str>(index_key(text, collation, nulls))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok::<_, &'static str>(index_line(label, &row[4], row[1] == "true", &keys, &row[2]))
    });
    facts.insert("indexes", sorted(indexes.collect::<Result<Vec<_>, _>>()?));

    let checks = postgres_rows(
        client,
        "SELECT pg_catalog.pg_get_constraintdef(oid, true) FROM pg_catalog.pg_constraint \
         WHERE conrelid = $1 AND contype = 'c'",
        relation,
    )?;
    let checks = checks
        .concat()
        .into_iter()
        .map(|text| as_sqlite(text.strip_prefix("CHECK").unwrap_or(&text)));
    facts.insert("checks", sorted(checks.collect()));

    let triggers = postgres_rows(
        client,
        "SELECT pg_catalog.pg_get_triggerdef(oid) FROM pg_catalog.pg_trigger \
         WHERE tgrelid = $1 AND NOT tgisinternal",
        relation,
    )?
    .concat()
    .iter()
    .map(|sql| trigger_header(sql, false))
    .collect::<Result<_, _>>()?;
    facts.insert("triggers", sorted(triggers));
    Ok(facts)
}

#[test]
fn parity_preserves_case_and_escapes_in_sql_literals() {
    assert!(
        as_sqlite("topic = 'overflow'") != as_sqlite("TOPIC = 'OVERFLOW'"),
        "parity folded the case of a predicate literal"
    );
    assert!(
        norm("TOPIC = 'A ''B'' (::text)'") == "topic='A ''B'' (::text)'",
        "parity changed the contents of a quoted literal"
    );
}

#[test]
fn parity_preserves_boolean_precedence() {
    assert!(
        norm("(a OR b) AND c") != norm("a OR (b AND c)"),
        "parity dropped grouping that changes boolean precedence"
    );
    assert!(
        norm("(((a OR b)) AND c)") == norm("(a OR b) AND c"),
        "parity kept duplicate grouping"
    );
    assert!(
        norm("((a = 1) AND (b IS NOT NULL))") == norm("a = 1 AND b IS NOT NULL"),
        "parity kept redundant comparison grouping"
    );
}

#[test]
fn parity_ignores_sqlite_checks_in_comments_and_literals() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch(
        "CREATE TABLE sample (\"CHECK(value)\" TEXT DEFAULT 'CHECK (0)', \
         value INTEGER /* CHECK (0) */ CHECK /* layout */ ((value + 1) > 0) \
         -- CHECK (0)\n);",
    )?;
    let (facts, _) = sqlite_facts(&sqlite, "sample")?;
    assert!(
        facts["checks"] == ["(value+1)>0"],
        "parity did not isolate the declared SQLite check"
    );
    Ok(())
}

#[test]
fn parity_refuses_sqlite_generated_columns() -> TestResult {
    for storage in ["VIRTUAL", "STORED"] {
        let sqlite = rusqlite::Connection::open_in_memory()?;
        sqlite.execute_batch(&format!(
            "CREATE TABLE sample (value INTEGER, computed INTEGER AS (value + 1) {storage})"
        ))?;
        assert!(
            sqlite_facts(&sqlite, "sample")
                .is_err_and(|error| error.to_string() == "unsupported SQLite generated column"),
            "parity accepted a generated SQLite column"
        );
    }
    Ok(())
}

#[test]
fn parity_refuses_sqlite_hidden_columns() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch("CREATE VIRTUAL TABLE sample USING fts5(value)")?;
    assert!(
        sqlite_facts(&sqlite, "sample")
            .is_err_and(|error| error.to_string() == "unsupported SQLite hidden column"),
        "parity accepted a hidden SQLite column"
    );
    Ok(())
}

#[test]
fn parity_refuses_unsupported_postgres_columns_and_constraints() -> TestResult {
    for (change, failure) in [
        (
            "ADD COLUMN computed bigint GENERATED ALWAYS AS (created_at + 1) STORED",
            "unsupported PostgreSQL generated column",
        ),
        (
            "DROP CONSTRAINT messages_recipient_fkey, \
             ADD FOREIGN KEY (recipient) REFERENCES {schema}.agents (id) NOT VALID",
            "unsupported PostgreSQL unvalidated foreign key",
        ),
        (
            "DROP CONSTRAINT messages_id_key, ADD UNIQUE (id) DEFERRABLE INITIALLY DEFERRED",
            "unsupported PostgreSQL deferrable unique or primary key constraint",
        ),
    ] {
        let workspace = migrated()?;
        let schema = &workspace.schema;
        let mut migrator = workspace.migrator()?;
        let change = change.replace("{schema}", schema);
        migrator
            .batch_execute(&format!("ALTER TABLE {schema}.messages {change}"))
            .map_err(safe("change the message table"))?;
        assert!(
            postgres_facts(&mut migrator, schema, "messages", &BTreeSet::new())
                .is_err_and(|error| error.to_string() == failure),
            "parity accepted an unsupported PostgreSQL column or constraint"
        );
    }
    Ok(())
}

#[test]
fn parity_removes_only_literal_casts() {
    for (cast, plain) in [
        ("expires_at::integer IS NOT NULL", "expires_at IS NOT NULL"),
        ("(expires_at + 1)::integer", "expires_at + 1"),
        ("length('active')::integer", "length('active')"),
        ("values_at[1]::integer", "values_at[1]"),
        ("ARRAY[expires_at]::integer[]", "ARRAY[expires_at]"),
    ] {
        assert!(norm(cast) != norm(plain), "parity hid an expression cast");
    }
    for (cast, plain) in [
        ("state = 'active'::text", "state = 'active'"),
        (
            "ARRAY['cli'::text, 'web'::text]::text[]",
            "ARRAY['cli', 'web']",
        ),
        ("ARRAY[(0)::bigint, (1)::bigint]", "ARRAY[0, 1]"),
        ("0::bigint", "0"),
    ] {
        assert!(norm(cast) == norm(plain), "parity kept a literal cast");
    }
}

#[test]
fn parity_reports_an_unexpected_sqlite_column_collation() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")?;
    let (expected, _) = sqlite_facts(&sqlite, "meta")?;
    sqlite.execute_batch(
        "DROP TABLE meta; \
         CREATE TABLE meta (key TEXT PRIMARY KEY, \
         value TEXT COLLATE /* use ASCII folding */ \"NOCASE\" NOT NULL -- COLLATE BINARY\n)",
    )?;
    let (actual, _) = sqlite_facts(&sqlite, "meta")?;
    assert!(
        differing_kinds(&actual, &expected) == "columns",
        "parity missed a collation change"
    );
    Ok(())
}

#[test]
fn sqlite_partial_index_predicates_ignore_layout_and_comments() -> TestResult {
    let (keys, predicate) = sqlite_index_parts(
        "CREATE INDEX \"ix(WHERE)\" ON probe (lower(\"value)\")) /* ) WHERE fake */\n\
         -- WHERE fake\n\t wHeRe\t/* ignore */ \"value)\" = 'keep WHERE text' -- ignore\n;",
        true,
    )?;
    assert!(
        keys == "lower(\"value)\")",
        "the index key list was read incorrectly"
    );
    assert!(
        predicate == "\"value)\"='keep WHERE text'",
        "the partial index predicate was read incorrectly"
    );
    for sql in [
        "CREATE INDEX probe_index ON probe (value) /* WHERE fake */",
        "CREATE INDEX probe_index ON probe (value) 'WHERE'",
        "CREATE INDEX probe_index ON probe (value) WHERE /* no expression */;",
    ] {
        assert!(
            sqlite_index_parts(sql, true).is_err(),
            "a partial index without a predicate was accepted"
        );
    }
    Ok(())
}

#[test]
fn parity_distinguishes_identity_modes() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch("CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT)")?;
    let (expected, _) = sqlite_facts(&sqlite, "messages")?;
    let mut catalog = [
        "seq",
        "bigint",
        "not null",
        "",
        "a",
        "",
        SQLITE_AUTOINCREMENT,
        "",
    ]
    .map(str::to_owned);
    let mut postgres = expected.clone();
    postgres.insert("columns", vec![postgres_column(&catalog)?]);
    assert!(postgres == expected, "AUTOINCREMENT must match ALWAYS");

    catalog[4] = "d".into();
    postgres.insert("columns", vec![postgres_column(&catalog)?]);
    assert!(
        differing_kinds(&postgres, &expected) == "columns",
        "parity missed an identity mode change"
    );
    catalog[6].clear();
    assert!(
        postgres_column(&catalog).is_err(),
        "an identity column without a backing sequence was accepted"
    );

    sqlite.execute_batch(
        "DROP TABLE messages; \
         CREATE TABLE messages (seq INTEGER PRIMARY KEY /* AUTOINCREMENT */)",
    )?;
    let (without_autoincrement, _) = sqlite_facts(&sqlite, "messages")?;
    assert!(
        differing_kinds(&without_autoincrement, &expected) == "columns",
        "parity missed the removal of AUTOINCREMENT"
    );
    Ok(())
}

#[test]
fn parity_distinguishes_postgres_identity_sequence_options() -> TestResult {
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "messages")?;
    assert!(
        postgres_facts(&mut migrator, schema, "messages", &named)? == expected,
        "the default identity sequence does not match SQLite AUTOINCREMENT"
    );
    for (change, restore) in [
        ("INCREMENT BY 2", "INCREMENT BY 1"),
        ("MINVALUE 0", "MINVALUE 1"),
        ("MAXVALUE 100", "MAXVALUE 9223372036854775807"),
        ("CYCLE", "NO CYCLE"),
        ("CACHE 10", "CACHE 1"),
        ("START WITH 10", "START WITH 1"),
    ] {
        let alter = format!("ALTER TABLE {schema}.messages ALTER COLUMN seq SET");
        migrator
            .batch_execute(&format!("{alter} {change}"))
            .map_err(safe("alter an identity sequence option"))?;
        let actual = postgres_facts(&mut migrator, schema, "messages", &named)?;
        assert!(
            differing_kinds(&actual, &expected) == "columns",
            "parity missed an identity sequence option change"
        );
        migrator
            .batch_execute(&format!("{alter} {restore}"))
            .map_err(safe("restore an identity sequence option"))?;
        assert!(
            postgres_facts(&mut migrator, schema, "messages", &named)? == expected,
            "the restored identity sequence does not match SQLite AUTOINCREMENT"
        );
    }
    Ok(())
}

#[test]
fn parity_distinguishes_index_key_collation_and_predicate_casts() -> TestResult {
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "agents")?;
    assert!(
        postgres_facts(&mut migrator, schema, "agents", &named)? == expected,
        "agent facts do not match before the index changes"
    );
    for (keys, expiry, failure) in [
        (
            "expires_at NULLS FIRST, id COLLATE \"default\"",
            "expires_at",
            "parity missed a change to the index key collation",
        ),
        (
            "expires_at NULLS FIRST, id",
            "expires_at::integer",
            "parity missed a narrowing cast in the index predicate",
        ),
    ] {
        migrator
            .batch_execute(&format!(
                "DROP INDEX {schema}.agents_expiry_due; \
                 CREATE INDEX agents_expiry_due ON {schema}.agents ({keys}) \
                 WHERE state = 'active' AND {expiry} IS NOT NULL"
            ))
            .map_err(safe("replace the agent expiry index"))?;
        let actual = postgres_facts(&mut migrator, schema, "agents", &named)?;
        assert!(
            differing_kinds(&actual, &expected) == "indexes",
            "{failure}"
        );
    }
    Ok(())
}

#[test]
fn parity_distinguishes_postgres_expression_index_collation() -> TestResult {
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "inbox_events")?;
    assert!(
        postgres_facts(&mut migrator, schema, "inbox_events", &named)? == expected,
        "inbox facts do not match before the collation change"
    );
    migrator
        .batch_execute(&format!(
            "DROP INDEX {schema}.inbox_events_message_item; \
             CREATE INDEX inbox_events_message_item ON {schema}.inbox_events \
                 ((data::jsonb #>> '{{data,message,ref,item}}') COLLATE \"default\" NULLS FIRST) \
                 WHERE kind = 'message_received'"
        ))
        .map_err(safe("change the inbox item index collation"))?;
    let actual = postgres_facts(&mut migrator, schema, "inbox_events", &named)?;
    assert!(
        differing_kinds(&actual, &expected) == "indexes",
        "parity missed a change to the expression index key collation"
    );
    Ok(())
}

#[test]
fn parity_distinguishes_postgres_index_access_methods() -> TestResult {
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "inbox_events")?;
    assert!(
        postgres_facts(&mut migrator, schema, "inbox_events", &named)? == expected,
        "inbox facts do not match before the access method change"
    );
    migrator
        .batch_execute(&format!(
            "DROP INDEX {schema}.inbox_events_retention; \
             CREATE INDEX inbox_events_retention ON {schema}.inbox_events USING hash (at)"
        ))
        .map_err(safe("change the inbox index access method"))?;
    let actual = postgres_facts(&mut migrator, schema, "inbox_events", &named)?;
    assert!(
        differing_kinds(&actual, &expected) == "indexes",
        "parity missed a change to the index access method"
    );
    Ok(())
}

#[test]
fn parity_distinguishes_postgres_index_null_placement() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "agents")?;
    assert!(
        postgres_facts(&mut migrator, schema, "agents", &named)? == expected,
        "agent facts do not match before the NULL placement change"
    );
    migrator
        .batch_execute(&format!(
            "DROP INDEX {schema}.agents_last_seen; \
             CREATE INDEX agents_last_seen ON {schema}.agents (last_seen_at)"
        ))
        .map_err(safe("change the agent index NULL placement"))?;
    let actual = postgres_facts(&mut migrator, schema, "agents", &named)?;
    assert!(
        differing_kinds(&actual, &expected) == "indexes",
        "parity missed a change to index NULL placement"
    );
    Ok(())
}

#[test]
fn parity_distinguishes_workspace_collations_from_catalog_collations() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let (sqlite, _directory) = live_sqlite()?;
    migrator
        .batch_execute(&format!(
            "CREATE COLLATION {schema}.\"C\" FROM pg_catalog.\"C\"; \
             ALTER TABLE {schema}.meta ALTER COLUMN value TYPE text COLLATE {schema}.\"C\"; \
             DROP INDEX {schema}.agents_expiry_due; \
             CREATE INDEX agents_expiry_due ON {schema}.agents \
                 (expires_at NULLS FIRST, id COLLATE {schema}.\"C\") \
                 WHERE state = 'active' AND expires_at IS NOT NULL"
        ))
        .map_err(safe("use a workspace collation in a column and an index"))?;
    for (table, kind) in [("meta", "columns"), ("agents", "indexes")] {
        let (mut expected, named) = sqlite_facts(&sqlite, table)?;
        if table == "meta" {
            expected
                .entry("triggers")
                .or_default()
                .push(META_WRITE_TRIGGER.into());
        }
        let actual = postgres_facts(&mut migrator, schema, table, &named)?;
        assert!(
            differing_kinds(&actual, &expected) == kind,
            "parity accepted a workspace collation with a catalog collation name"
        );
    }
    Ok(())
}

#[test]
fn parity_refuses_postgres_foreign_keys_to_another_workspace() -> TestResult {
    let other = migrated()?;
    let workspace = migrated()?;
    let schema = workspace.schema.as_str();
    let mut admin = workspace.admin()?;
    let (sqlite, _directory) = live_sqlite()?;
    let (expected, named) = sqlite_facts(&sqlite, "messages")?;
    assert!(
        postgres_facts(&mut admin, schema, "messages", &named)? == expected,
        "message facts do not match before the foreign key change"
    );
    admin
        .batch_execute(&format!(
            "ALTER TABLE {schema}.messages DROP CONSTRAINT messages_recipient_fkey, \
             ADD FOREIGN KEY (recipient) REFERENCES {}.agents (id)",
            other.schema
        ))
        .map_err(safe("redirect the message foreign key"))?;
    assert!(
        postgres_facts(&mut admin, schema, "messages", &named).is_err_and(|error| error
            .to_string()
            == "PostgreSQL foreign key references another schema"),
        "parity accepted a foreign key to another workspace"
    );
    Ok(())
}

#[test]
fn parity_requires_autoincrement_for_the_writer_assigned_event_sequence() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch("CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT)")?;
    let (expected, _) = sqlite_facts(&sqlite, "events")?;
    let catalog = ["seq", "bigint", "not null", "", "", "", "", ""].map(str::to_owned);
    let mut postgres = expected.clone();
    postgres.insert("columns", vec![postgres_column(&catalog)?]);
    assert!(
        postgres == expected,
        "events.seq must not use PostgreSQL identity"
    );

    sqlite.execute_batch("DROP TABLE events; CREATE TABLE events (seq INTEGER PRIMARY KEY)")?;
    assert!(
        sqlite_facts(&sqlite, "events").is_err(),
        "parity missed the removal of AUTOINCREMENT from events.seq"
    );
    Ok(())
}

#[test]
fn parity_distinguishes_foreign_key_modes_per_constraint() -> TestResult {
    let sqlite = rusqlite::Connection::open_in_memory()?;
    sqlite.execute_batch(
        "CREATE TABLE parent (id INTEGER PRIMARY KEY); \
         CREATE TABLE pair (id INTEGER, group_id INTEGER, PRIMARY KEY (id, group_id)); \
         CREATE TABLE child ( \
             direct INTEGER REFERENCES parent(id) NOT DEFERRABLE, \
             early INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY IMMEDIATE, \
             delayed INTEGER, group_id INTEGER, \
             CONSTRAINT fk FOREIGN KEY (delayed, group_id) REFERENCES pair(id, group_id) \
                 ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)",
    )?;
    let (expected, _) = sqlite_facts(&sqlite, "child")?;
    let mut catalog = [
        [
            "direct",
            "parent",
            "id",
            "NO ACTION",
            "NO ACTION",
            "false",
            "false",
        ],
        [
            "early",
            "parent",
            "id",
            "NO ACTION",
            "NO ACTION",
            "true",
            "false",
        ],
        [
            "delayed,group_id",
            "pair",
            "id,group_id",
            "NO ACTION",
            "CASCADE",
            "true",
            "true",
        ],
    ]
    .map(|row| row.map(str::to_owned));
    let mut postgres = expected.clone();
    let keys =
        |rows: &[[String; 7]]| sorted(rows.iter().map(|row| postgres_foreign_key(row)).collect());
    postgres.insert("foreign keys", keys(&catalog));
    assert!(
        postgres == expected,
        "parity did not match mixed foreign key modes"
    );

    catalog[0][5] = "true".into();
    postgres.insert("foreign keys", keys(&catalog));
    assert!(
        differing_kinds(&postgres, &expected) == "foreign keys",
        "parity missed a deferrability change on one foreign key"
    );

    catalog[0][5] = "false".into();
    catalog[1][6] = "true".into();
    catalog[2][6] = "false".into();
    postgres.insert("foreign keys", keys(&catalog));
    assert!(
        differing_kinds(&postgres, &expected) == "foreign keys",
        "parity missed an initial mode swapped between foreign keys"
    );
    Ok(())
}

#[test]
fn harness_references_preserve_utf8_with_nul() -> TestResult {
    let workspace = migrated()?;
    let mut runtime = workspace.runtime()?;
    let harness_ref = "session\0référence";
    assert!(
        board_core::agent::validate_harness_ref(Some(harness_ref)).is_ok(),
        "the harness reference must remain valid"
    );
    runtime
        .batch_execute(&insert_agent(&workspace.schema, "agent", "agent", 1))
        .map_err(safe("insert the agent"))?;
    let stored: Vec<u8> = runtime
        .query_one(
            &format!(
                "UPDATE {}.agents SET harness_ref = $1 WHERE id = 'agent' RETURNING harness_ref",
                workspace.schema
            ),
            &[&harness_ref.as_bytes()],
        )
        .map_err(safe("write the harness reference"))?
        .try_get(0)
        .map_err(safe("read the harness reference"))?;
    assert!(
        stored == harness_ref.as_bytes(),
        "the harness reference lost bytes"
    );
    Ok(())
}

#[test]
fn message_received_index_rejects_raw_nul_channels() -> TestResult {
    let workspace = migrated()?;
    let mut runtime = workspace.runtime()?;
    let schema = &workspace.schema;
    let recipient = AgentId::new().to_string();
    let message = MessageId::new();
    let item = ItemId::Task(board_core::TaskId::new()).to_string();
    runtime
        .batch_execute(&insert_agent(schema, &recipient, "agent", 1))
        .map_err(safe("insert the recipient"))?;
    let data = format!(
        r#"{{"message":{{"id":"{message}","recipient":"{recipient}","kind":"direct",
            "created_at":1,"ref":{{"item":"{item}","channel":"chn_123"}}}}}}"#
    );
    let projection = InboxEventBody::decode(
        "message_received",
        data.parse().map_err(|_| "invalid test JSON")?,
    )
    .map_err(|_| "invalid test message summary")?;
    assert!(
        matches!(projection, Some(InboxEventBody::MessageReceived { message })
            if message.reference.as_ref().is_some_and(|reference|
                reference.channel.as_deref() == Some("chn_123") && reference.validate().is_ok())),
        "the test message must have a valid channel"
    );
    let insert = format!(
        "INSERT INTO {schema}.inbox_events (recipient, seq, tag, at, kind, data) \
         VALUES ($1, 1, 1, 1, 'message_received', $2)"
    );
    let bad_channel = data.replace("chn_123", r"chn_\u0000bad");
    let projection = InboxEventBody::decode(
        "message_received",
        bad_channel.parse().map_err(|_| "invalid test JSON")?,
    )
    .map_err(|_| "could not decode a legacy message summary")?;
    assert!(
        matches!(projection, Some(InboxEventBody::MessageReceived { message })
            if message.reference.as_ref().is_some_and(|reference| reference.validate().is_err())),
        "write validation accepted a NUL channel"
    );
    let payload = |data: &str| format!(r#"{{"kind":"message_received","data":{data}}}"#);
    let result = runtime.execute(&insert, &[&recipient, &payload(&bad_channel)]);
    assert!(
        sqlstate(result).as_deref() == Some("SQLSTATE 22P05"),
        "PostgreSQL accepted a raw NUL channel"
    );
    runtime
        .execute(&insert, &[&recipient, &payload(&data)])
        .map_err(safe("insert a validated message summary"))?;
    let stored: String = runtime
        .query_one(
            &format!(
                "SELECT data::pg_catalog.jsonb OPERATOR(pg_catalog.#>>) '{{data,message,ref,item}}' \
                 FROM {schema}.inbox_events WHERE kind = 'message_received'"
            ),
            &[],
        )
        .map_err(safe("extract the indexed item"))?
        .try_get(0)
        .map_err(safe("read the indexed item"))?;
    assert!(
        stored == item,
        "the indexed item differs from the message reference"
    );
    Ok(())
}

fn snapshot_pg_table(
    client: &mut Client,
    schema: &str,
    table: &str,
    drop_key: Option<&str>,
) -> Result<Vec<String>, String> {
    let extra = if table == "items" {
        " - 'owner_assigned_at'"
    } else {
        ""
    };
    let expr = match drop_key {
        Some(key) => format!("(to_jsonb(r){extra} - '{key}')::text"),
        None => format!("(to_jsonb(r){extra})::text"),
    };
    client
        .query_one(
            &format!(
                "SELECT ARRAY(SELECT {expr} FROM {schema}.{table} r ORDER BY ({expr}) COLLATE \"C\")"
            ),
            &[],
        )
        .map_err(safe("snapshot table rows"))?
        .try_get(0)
        .map_err(safe("extract table snapshot"))
}

fn pg_workspace_tables(client: &mut Client, schema: &str) -> Result<Vec<String>, String> {
    client
        .query_one(
            "SELECT ARRAY(SELECT tablename::text FROM pg_catalog.pg_tables \
             WHERE schemaname = $1 ORDER BY tablename COLLATE \"C\")",
            &[&schema],
        )
        .map_err(safe("list workspace tables"))?
        .try_get(0)
        .map_err(safe("extract workspace tables"))
}

#[test]
fn project_milestones_upgrade_from_13_and_constraints() -> TestResult {
    let workspace = title_fold_workspace(13)?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    seed_slug_owner(&mut migrator, schema)?;
    let board: String = migrator
        .query_one(&format!("SELECT id FROM {schema}.boards LIMIT 1"), &[])
        .map_err(safe("read board"))?
        .try_get(0)
        .map_err(safe("extract board"))?;
    let agent: String = migrator
        .query_one(&format!("SELECT id FROM {schema}.agents LIMIT 1"), &[])
        .map_err(safe("read agent"))?
        .try_get(0)
        .map_err(safe("extract agent"))?;
    let p_status = board_core::StatusId::new().to_string();
    let t_status = board_core::StatusId::new().to_string();
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.board_members(board_id,agent_id,joined_at,role) \
                 VALUES($1,$2,1,'admin')"
            ),
            &[&board, &agent],
        )
        .map_err(safe("seed board_member"))?;
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.statuses(id,board_id,kind,name,category,position,data)
                 VALUES ($1,$3,'project','Active','active',0,'{{}}'),
                        ($2,$3,'task','Todo','queued',0,'{{}}')"
            ),
            &[&p_status, &t_status, &board],
        )
        .map_err(safe("seed statuses"))?;
    let p1 = board_core::ProjectId::new().to_string();
    let p2 = board_core::ProjectId::new().to_string();
    let t1 = board_core::TaskId::new().to_string();
    let t2 = board_core::TaskId::new().to_string();
    for (id, kind, st, num, proj, cc) in [
        (&p1, "project", &p_status, 1_i64, None::<&str>, 0_i64),
        (&p2, "project", &p_status, 2, None, 0),
        (&t1, "task", &t_status, 3, Some(p1.as_str()), 1),
        (&t2, "task", &t_status, 4, None, 0),
    ] {
        migrator
            .execute(
                &format!(
                    "INSERT INTO {schema}.items(id,board_id,kind,status_id,number,title,description,priority,rank,project_id,version,comment_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data,title_fold)
                     VALUES($1,$2,$3,$4,$5,'T','',0,'a0',$6,1,$7,$8,'A',1,1,1,'{{}}','{{}}','t')"
                ),
                &[id, &board, &kind, st, &num, &proj, &cc, &agent],
            )
            .map_err(safe("seed item"))?;
    }
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.item_fields(item,key,value) VALUES($1,'milestone','MVP')"
            ),
            &[&t1],
        )
        .map_err(safe("seed item_field"))?;
    let comment_id = board_core::CommentId::new().to_string();
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.comments(id,item_id,created_at,author,author_name,data)
                 VALUES($1,$2,2,$3,'A','{{\"body\":\"pre-upgrade\"}}')"
            ),
            &[&comment_id, &t1, &agent],
        )
        .map_err(safe("seed comment"))?;
    let store_id_before: String = migrator
        .query_one(
            &format!("SELECT value FROM {schema}.meta WHERE key='store_id'"),
            &[],
        )
        .map_err(safe("read store_id before upgrade"))?
        .try_get(0)
        .map_err(safe("extract store_id before upgrade"))?;
    let v13_tables: Vec<String> = pg_workspace_tables(&mut migrator, schema)?
        .into_iter()
        .filter(|table| table != "meta")
        .collect();
    assert!(
        !v13_tables.iter().any(|t| t == "project_milestones"),
        "real v13 workspace must not have project_milestones"
    );
    let seeded_tables = [
        "agents",
        "board_aliases",
        "board_members",
        "board_slug_locks",
        "boards",
        "comments",
        "item_fields",
        "items",
        "settings",
        "statuses",
    ];
    let mut before_rows = BTreeMap::new();
    for table in &v13_tables {
        let drop_key = (table == "items").then_some("milestone_id");
        let rows = snapshot_pg_table(&mut migrator, schema, table, drop_key)?;
        if seeded_tables.contains(&table.as_str()) {
            assert!(!rows.is_empty(), "{table} must be populated before upgrade");
        }
        before_rows.insert(table.clone(), rows);
    }

    let outcome = migrate(&workspace.migrator_config(), NoTls, schema)?;
    assert_eq!(outcome.from_version, 13);
    assert_eq!(outcome.store_id.to_string(), store_id_before);
    workspace.grant_store_access()?;
    let runtime_store_id = open_runtime(&mut workspace.runtime()?, schema, None)?;
    assert_eq!(runtime_store_id.to_string(), store_id_before);
    let meta_rows = meta(&mut migrator, schema)?;
    assert_eq!(meta_rows.len(), 3);
    assert_eq!(meta_rows["store_id"], store_id_before);
    assert_eq!(meta_rows["postgres_schema"], CURRENT_VERSION.to_string());
    assert_eq!(meta_rows["sqlite_schema"], SCHEMA_VERSION.to_string());

    for table in &v13_tables {
        let drop_key = (table == "items").then_some("milestone_id");
        let after = snapshot_pg_table(&mut migrator, schema, table, drop_key)?;
        assert_eq!(after, before_rows[table], "{table} rows changed on upgrade");
    }
    let milestone_rows: i64 = migrator
        .query_one(
            &format!("SELECT count(*) FROM {schema}.project_milestones"),
            &[],
        )
        .map_err(safe("count project_milestones"))?
        .try_get(0)
        .map_err(safe("extract project_milestones count"))?;
    assert_eq!(milestone_rows, 0);
    let non_null_milestones: i64 = migrator
        .query_one(
            &format!("SELECT count(*) FROM {schema}.items WHERE milestone_id IS NOT NULL"),
            &[],
        )
        .map_err(safe("count non-null milestone_id"))?
        .try_get(0)
        .map_err(safe("extract non-null milestone_id count"))?;
    assert_eq!(non_null_milestones, 0);

    let m1 = board_core::MilestoneId::new().to_string();
    let m2 = board_core::MilestoneId::new().to_string();
    let insert_ms = format!(
        "INSERT INTO {schema}.project_milestones(id,project_id,name,name_fold,position) \
         VALUES($1,$2,$3,$4,$5)"
    );
    let set_ms = format!("UPDATE {schema}.items SET milestone_id=$1 WHERE id=$2");
    assert!(
        migrator
            .execute(&insert_ms, &[&m1, &t1, &"Bad", &"bad", &0_i64])
            .is_err()
    );
    migrator
        .execute(&insert_ms, &[&m1, &p1, &"MVP", &"mvp", &0_i64])
        .map_err(safe("insert m1"))?;
    // Guard: a project that owns milestones cannot change kind away from 'project'.
    assert!(
        migrator
            .execute(
                &format!("UPDATE {schema}.items SET kind='task' WHERE id=$1"),
                &[&p1],
            )
            .is_err()
    );
    migrator
        .execute(&insert_ms, &[&m2, &p2, &"MVP", &"mvp", &0_i64])
        .map_err(safe("insert m2"))?;
    assert!(
        migrator
            .execute(
                &insert_ms,
                &[
                    &board_core::MilestoneId::new().to_string(),
                    &p1,
                    &"mvp",
                    &"mvp",
                    &1_i64,
                ],
            )
            .is_err()
    );
    let m3 = board_core::MilestoneId::new().to_string();
    migrator
        .execute(&insert_ms, &[&m3, &p1, &"Phase 2", &"phase 2", &1_i64])
        .map_err(safe("insert m3"))?;
    let reparent_err = migrator
        .execute(
            &format!("UPDATE {schema}.project_milestones SET project_id=$1 WHERE id=$2"),
            &[&p2, &m3],
        )
        .err()
        .ok_or("reparenting a milestone must fail")?;
    assert_eq!(
        reparent_err
            .as_db_error()
            .map(postgres::error::DbError::message),
        Some("milestone_project_immutable")
    );
    migrator
        .execute(
            &format!("DELETE FROM {schema}.project_milestones WHERE id=$1"),
            &[&m3],
        )
        .map_err(safe("delete m3"))?;
    assert!(migrator.execute(&set_ms, &[&m1, &p1]).is_err());
    assert!(migrator.execute(&set_ms, &[&m1, &t2]).is_err());
    assert!(migrator.execute(&set_ms, &[&m2, &t1]).is_err());
    migrator
        .execute(&set_ms, &[&m1, &t1])
        .map_err(safe("assign m1"))?;
    let del_ms = format!("DELETE FROM {schema}.project_milestones WHERE id=$1");
    assert!(migrator.execute(&del_ms, &[&m1]).is_err());
    migrator
        .execute(
            &format!("UPDATE {schema}.items SET milestone_id=NULL WHERE id=$1"),
            &[&t1],
        )
        .map_err(safe("clear m1"))?;
    migrator
        .execute(&del_ms, &[&m1])
        .map_err(safe("delete m1"))?;
    migrator
        .batch_execute(&format!("DROP INDEX {schema}.items_milestone"))
        .map_err(safe("drop items_milestone"))?;
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None),
        Err(RuntimeOpenError::SchemaCorrupt)
    );
    Ok(())
}

#[test]
fn project_milestones_downgrade_14_to_13_guards() -> TestResult {
    let workspace = migrated()?;
    let schema = &workspace.schema;
    let mut migrator = workspace.migrator()?;
    let latest = meta(&mut migrator, schema)?;
    let v15 = version_fifteen_fixture_sql(schema)?;
    migrator
        .batch_execute(&v15)
        .map_err(safe("make v15 fixture"))?;
    let appearance_step = include_str!("../../../../docs/postgres.md")
        .split_once("### Downgrade from version 15 to version 14")
        .and_then(|(_, after)| {
            after.split_once(
                "```sql
",
            )
        })
        .and_then(|(_, after)| after.split_once("```"))
        .ok_or("documented downgrade 15 to 14 SQL")?
        .0
        .replace(r#""__workspace__""#, &format!(r#""{schema}""#));
    migrator
        .batch_execute(&appearance_step)
        .map_err(safe("downgrade 15 to 14"))?;
    seed_slug_owner(&mut migrator, schema)?;
    let board: String = migrator
        .query_one(&format!("SELECT id FROM {schema}.boards LIMIT 1"), &[])
        .map_err(safe("read board"))?
        .try_get(0)
        .map_err(safe("extract board"))?;
    let agent: String = migrator
        .query_one(&format!("SELECT id FROM {schema}.agents LIMIT 1"), &[])
        .map_err(safe("read agent"))?
        .try_get(0)
        .map_err(safe("extract agent"))?;
    let p_status = board_core::StatusId::new().to_string();
    let t_status = board_core::StatusId::new().to_string();
    migrator
        .execute(
            &format!(
                "INSERT INTO {schema}.statuses(id,board_id,kind,name,category,position,data)
                 VALUES ($1,$3,'project','Active','active',0,'{{}}'),
                        ($2,$3,'task','Todo','queued',0,'{{}}')"
            ),
            &[&p_status, &t_status, &board],
        )
        .map_err(safe("seed statuses"))?;
    let p1 = board_core::ProjectId::new().to_string();
    let t1 = board_core::TaskId::new().to_string();
    for (id, kind, st, num, proj) in [
        (&p1, "project", &p_status, 1_i64, None::<&str>),
        (&t1, "task", &t_status, 2, Some(p1.as_str())),
    ] {
        migrator
            .execute(
                &format!(
                    "INSERT INTO {schema}.items(id,board_id,kind,status_id,number,title,description,priority,rank,project_id,version,comment_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data,title_fold)
                     VALUES($1,$2,$3,$4,$5,'T','',0,'a0',$6,1,0,$7,'A',1,1,1,'{{}}','{{}}','t')"
                ),
                &[id, &board, &kind, st, &num, &proj, &agent],
            )
            .map_err(safe("seed item"))?;
    }
    let step = include_str!("../../../../docs/postgres.md")
        .split_once("### Downgrade from version 14 to version 13")
        .and_then(|(_, after)| after.split_once("```sql\n"))
        .and_then(|(_, after)| after.split_once("```"))
        .ok_or("documented downgrade 14 to 13 SQL")?
        .0
        .replace(r#""__workspace__""#, &format!(r#""{schema}""#));
    let before = meta(&mut migrator, schema)?;
    assert_eq!(before["postgres_schema"], "14");
    assert_eq!(before["sqlite_schema"], "51");
    let upgrade = || migrate(&workspace.migrator_config(), NoTls, schema);
    let seed = format!(
        "INSERT INTO {schema}.events(seq,tag,at,actor_name,kind,data) VALUES
         (1,7,11,'tester','settings_changed','{{\"key\":\"fixture\",\"value\":true}}');
         UPDATE {schema}.items SET data='{{\"color\":null}}' WHERE id='{p1}'"
    );
    migrator
        .batch_execute(&seed)
        .map_err(safe("seed event and reserved item key"))?;
    assert!(matches!(
        upgrade(),
        Err(MigrateError::Database { sqlstate: Some(code) }) if code == "P0001"
    ));
    assert_eq!(meta(&mut migrator, schema)?, before);
    let restore = format!("UPDATE {schema}.items SET data='{{}}' WHERE id=$1");
    migrator
        .execute(&restore, &[&p1])
        .map_err(safe("restore item data"))?;
    let tables = ["items", "events"];
    let saved = tables.map(|table| snapshot_pg_table(&mut migrator, schema, table, None));
    assert_eq!(upgrade()?.from_version, 14);
    assert_eq!(meta(&mut migrator, schema)?, latest);
    for (table, rows) in tables.into_iter().zip(saved) {
        let migrated = snapshot_pg_table(&mut migrator, schema, table, None)?;
        assert_eq!(migrated, rows?);
    }
    migrator
        .batch_execute(&v15)
        .map_err(safe("restore v15 fixture"))?;
    migrator
        .batch_execute(&appearance_step)
        .map_err(safe("restore version 14"))?;

    // Refuses when a milestone row exists, and when a task carries a milestone.
    let m1 = board_core::MilestoneId::new().to_string();
    let inner = step
        .trim_start()
        .strip_prefix("BEGIN;")
        .ok_or("BEGIN prefix")?;
    for seed in [
        format!(
            "INSERT INTO {schema}.project_milestones(id,project_id,name,name_fold,position) \
             VALUES('{m1}','{p1}','MVP','mvp',0)"
        ),
        format!(
            "INSERT INTO {schema}.project_milestones(id,project_id,name,name_fold,position) \
             VALUES('{m1}','{p1}','MVP','mvp',0); \
             UPDATE {schema}.items SET milestone_id='{m1}' WHERE id='{t1}'"
        ),
    ] {
        migrator
            .batch_execute(&format!("BEGIN; {seed}"))
            .map_err(safe("seed milestone data"))?;
        let err = migrator
            .batch_execute(inner)
            .err()
            .ok_or("downgrade accepted milestone data")?;
        assert_eq!(
            err.as_db_error().map(postgres::error::DbError::message),
            Some("project milestone data must be absent")
        );
        migrator
            .batch_execute("ROLLBACK")
            .map_err(safe("roll back refused downgrade"))?;
        assert_eq!(meta(&mut migrator, schema)?, before);
    }

    // Succeeds when milestone data is absent, lands on (13, 50), refuses rerun at 13, and re-upgrades cleanly.
    migrator
        .batch_execute(&step)
        .map_err(safe("downgrade 14 to 13"))?;
    let down = meta(&mut migrator, schema)?;
    assert_eq!(down["postgres_schema"], "13");
    assert_eq!(down["sqlite_schema"], "50");
    assert_eq!(down["store_id"], before["store_id"]);
    let rerun_err = migrator
        .batch_execute(&step)
        .err()
        .ok_or("downgrade accepted version 13")?;
    assert_eq!(
        rerun_err
            .as_db_error()
            .map(postgres::error::DbError::message),
        Some("this step needs postgres_schema 14 and sqlite_schema 51")
    );
    migrator
        .batch_execute("ROLLBACK")
        .map_err(safe("roll back wrong-version downgrade"))?;

    let outcome = migrate(&workspace.migrator_config(), NoTls, schema)?;
    assert_eq!(outcome.from_version, 13);
    assert_eq!(outcome.store_id.to_string(), before["store_id"]);
    workspace.grant_store_access()?;
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, schema, None)?.to_string(),
        before["store_id"]
    );
    assert_eq!(meta(&mut migrator, schema)?, latest);
    Ok(())
}

#[test]
fn the_ported_tables_match_the_live_sqlite_schema() -> TestResult {
    let workspace = migrated()?;
    let mut admin = workspace.admin()?;
    let (sqlite, _directory) = live_sqlite()?;
    for table in PORTED {
        if table == "blob_states" {
            continue;
        }
        let (mut expected, mut named) = sqlite_facts(&sqlite, table)?;
        if matches!(table, "wiki_pages" | "wiki_revisions") {
            let sqlite_markdown = column_line("markdown", "text", "not null", "", "none", "C", "");
            if let Some(markdown) = expected
                .entry("columns")
                .or_default()
                .iter_mut()
                .find(|column| **column == sqlite_markdown)
            {
                *markdown = column_line("markdown", "bytea", "not null", "", "none", "", "");
            }
        }
        if table == "wiki_pages" {
            named.insert("wiki_pages_path_lookup".into());
            let indexes = expected.entry("indexes").or_default();
            let board = index_key("board_id", "C", "");
            let sqlite_unique = index_line(
                "(constraint)",
                "btree",
                true,
                &[board.clone(), index_key("path", "C", "")],
                "",
            );
            if let Some(lookup) = indexes.iter_mut().find(|index| **index == sqlite_unique) {
                *lookup = index_line(
                    "wiki_pages_path_lookup",
                    "btree",
                    false,
                    &[board, index_key("left(path, 256)", "C", "first")],
                    "",
                );
            }
            expected.entry("triggers").or_default().extend([
                "create trigger wiki_pages_guard_path before insert or update of board_id path".into(),
                "create trigger wiki_pages_lock_path_writes before insert or update of board_id path".into(),
            ]);
        }
        if table == "items" {
            named.insert("items_title_trgm".into());
        }
        let mut actual = postgres_facts(&mut admin, &workspace.schema, table, &named)?;
        match table {
            "items" => {
                actual
                    .entry("indexes")
                    .or_default()
                    .retain(|index| !index.starts_with("items_title_trgm "));
                let cols = expected.entry("columns").or_default();
                let pos = cols
                    .iter()
                    .position(|c| c.starts_with("milestone_id "))
                    .unwrap_or(cols.len());
                cols.insert(
                    pos,
                    column_line("title_fold", "text", "not null", "", "none", "C", ""),
                );
            }
            "attachments" => {
                expected.entry("foreign keys").or_default().push(
                    "blob_key blob_states key NO ACTION NO ACTION deferrable=false initially_deferred=false".into(),
                );
                expected.entry("foreign keys").or_default().sort();
                expected
                    .entry("checks")
                    .or_default()
                    .insert(0, "blob_key=concat('sha256/',sha256)".into());
            }
            "blob_erasures" => {
                expected.entry("columns").or_default().push(column_line(
                    "generation",
                    "numeric",
                    "not null",
                    "",
                    "none",
                    "",
                    "",
                ));
                expected.entry("checks").or_default().push(
                    "generation>=1andgeneration<='18446744073709551615'andgeneration=trunc(generation)".into(),
                );
                expected.entry("foreign keys").or_default().push(
                    "key blob_states key NO ACTION NO ACTION deferrable=false initially_deferred=false".into(),
                );
            }
            "comments" => {
                for key in expected.entry("foreign keys").or_default() {
                    if key.starts_with("resolved_by_comment comments id NO ACTION NO ACTION ") {
                        *key = key.replacen("NO ACTION NO ACTION", "NO ACTION SET NULL", 1);
                    }
                }
                for trigger in expected.entry("triggers").or_default() {
                    *trigger =
                        trigger.replace("before delete", "before update of resolved_by_comment");
                }
            }
            "meta" => expected
                .entry("triggers")
                .or_default()
                .push(META_WRITE_TRIGGER.into()),
            _ => (),
        }
        // Full equality. The message names only constants and local data.
        assert!(
            actual == expected,
            "PostgreSQL table {table} differs from SQLite in: {}",
            differing_kinds(&actual, &expected)
        );
    }
    Ok(())
}
