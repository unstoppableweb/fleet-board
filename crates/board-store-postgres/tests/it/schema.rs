//! Checks for PostgreSQL migrations: clean install, upgrade, refusal of a
//! newer version, workspace isolation, and live parity with SQLite.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    thread,
    time::{Duration, Instant},
};

use board_core::StoreId;
use board_store_postgres::{CURRENT_VERSION, MigrateError, migrate};
use postgres::{Client, GenericClient, IsolationLevel};

use crate::{
    fixture::{Workspace, sqlstate},
    harness::{TestResult, safe},
};

/// The tables that PostgreSQL migrations port from SQLite schema 43.
const PORTED: [&str; 19] = [
    "agents",
    "board_aliases",
    "board_members",
    "board_watches",
    "boards",
    "deliveries",
    "delivery_channels",
    "events",
    "hook_cursors",
    "idempotency",
    "inbox_events",
    "inbox_overflow_items",
    "inbox_overflow_topics",
    "instruction_revisions",
    "labels",
    "messages",
    "meta",
    "settings",
    "statuses",
];

const INSUFFICIENT_PRIVILEGE: &str = "SQLSTATE 42501";
const UNDEFINED_TABLE: &str = "SQLSTATE 42P01";
const UNIQUE_VIOLATION: &str = "SQLSTATE 23505";
const SLUG_RESERVED: &str = "SQLSTATE FB001";
const SERIALIZATION_FAILURE: &str = "SQLSTATE 40001";

/// A new workspace at the current version.
fn migrated() -> Result<Workspace, Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&mut workspace.migrator()?, &workspace.schema)?;
    workspace.grant_runtime_access()?;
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
               AND tablename NOT IN ('migration_lock', 'board_slug_locks') ORDER BY 1",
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

#[test]
fn a_fresh_workspace_migrates_once_and_keeps_its_store_id() -> TestResult {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    migrate(&mut migrator, &workspace.schema)?;
    let first = meta(&mut migrator, &workspace.schema)?;
    assert_eq!(CURRENT_VERSION, 4);
    assert!(
        first.get("postgres_schema").map(String::as_str) == Some("4"),
        "meta does not record PostgreSQL schema version 4"
    );
    assert!(
        first.get("sqlite_schema").map(String::as_str) == Some("43"),
        "meta does not record SQLite schema version 43"
    );
    first
        .get("store_id")
        .ok_or("no store_id")?
        .parse::<StoreId>()
        .map_err(|_| "store_id is not a valid store id")?;
    assert!(first.len() == 3, "meta does not have exactly three rows");
    assert!(
        tables(&mut migrator, &workspace.schema)? == PORTED,
        "the workspace schema does not hold exactly the ported tables"
    );

    migrate(&mut migrator, &workspace.schema)?;
    assert!(
        meta(&mut migrator, &workspace.schema)? == first,
        "a second migration changed meta"
    );
    Ok(())
}

#[test]
fn a_version_one_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    let schema = &workspace.schema;
    let store_id = StoreId::new().to_string();
    let mut setup = migrator
        .transaction()
        .map_err(safe("start version 1 setup"))?;
    setup
        .batch_execute(&format!(
            "SET LOCAL search_path TO {schema}, pg_catalog, pg_temp"
        ))
        .map_err(safe("set the version 1 search path"))?;
    setup
        .batch_execute(include_str!("../../migrations/0001_replica_inputs.sql"))
        .map_err(safe("apply migration 0001"))?;
    setup
        .execute(
            "INSERT INTO meta (key, value) VALUES ('postgres_schema', '1'), ('store_id', $1)",
            &[&store_id],
        )
        .map_err(safe("write version 1 metadata"))?;
    setup
        .batch_execute(&insert_agent(schema, "agent_a", "Alice", 1))
        .map_err(safe("insert a version 1 agent"))?;
    setup
        .batch_execute(
            "INSERT INTO events (seq, tag, at, actor, actor_name, kind, data) \
                VALUES (1, 1, 1, 'agent_a', 'Alice', 'agent_registered', '{}'); \
             INSERT INTO messages (id, recipient, body, kind, created_at, data) \
                VALUES ('message_a', 'agent_a', 'fixture message', 'message', 1, '{}'); \
             INSERT INTO inbox_events (recipient, seq, tag, at, kind, data) \
                VALUES ('agent_a', 1, 1, 1, 'message_received', '{}');",
        )
        .map_err(safe("insert version 1 replica rows"))?;
    setup.commit().map_err(safe("commit version 1 setup"))?;

    let replica_rows = |client: &mut Client| -> Result<Vec<String>, String> {
        client
            .query_one(
                &format!(
                    "SELECT ARRAY[(SELECT to_jsonb(agent)::text FROM {schema}.agents agent), \
                                  (SELECT to_jsonb(event)::text FROM {schema}.events event), \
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
    expected_meta.insert("postgres_schema".into(), "4".into());

    for _ in 0..2 {
        migrate(&mut migrator, schema)?;
        assert!(
            meta(&mut migrator, schema)? == expected_meta,
            "migration did not update only the PostgreSQL schema version to 4"
        );
        assert!(
            replica_rows(&mut migrator)? == before,
            "migration changed existing replica rows"
        );
        assert!(
            tables(&mut migrator, schema)? == PORTED,
            "the upgraded workspace does not hold exactly the ported tables"
        );
    }
    Ok(())
}

#[test]
fn a_version_two_workspace_upgrades_and_preserves_existing_rows() -> TestResult {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    let schema = &workspace.schema;
    let store_id = StoreId::new().to_string();
    let mut setup = migrator
        .transaction()
        .map_err(safe("start version 2 setup"))?;
    setup
        .batch_execute(&format!(
            "SET LOCAL search_path TO {schema}, pg_catalog, pg_temp"
        ))
        .map_err(safe("set the version 2 search path"))?;
    setup
        .batch_execute(include_str!("../../migrations/0001_replica_inputs.sql"))
        .map_err(safe("apply migration 0001"))?;
    setup
        .batch_execute(include_str!("../../migrations/0002_operational_tables.sql"))
        .map_err(safe("apply migration 0002"))?;
    setup
        .execute(
            "INSERT INTO meta (key, value) VALUES ('postgres_schema', '2'), ('store_id', $1)",
            &[&store_id],
        )
        .map_err(safe("write version 2 metadata"))?;
    setup
        .batch_execute(&insert_agent(schema, "agent_a", "Alice", 1))
        .map_err(safe("insert a version 2 agent"))?;
    setup
        .batch_execute("INSERT INTO hook_cursors (agent, session, seq) VALUES ('agent_a', 's1', 7)")
        .map_err(safe("insert a version 2 hook cursor"))?;
    setup.commit().map_err(safe("commit version 2 setup"))?;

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
    expected_meta.insert("postgres_schema".into(), "4".into());

    migrate(&mut migrator, schema)?;
    assert!(
        meta(&mut migrator, schema)? == expected_meta,
        "the version 2 upgrade changed metadata other than the PostgreSQL version"
    );
    assert!(
        existing_rows(&mut migrator)? == before,
        "the version 2 upgrade changed existing rows"
    );
    assert!(
        tables(&mut migrator, schema)? == PORTED,
        "the version 2 upgrade did not create exactly the ported tables"
    );
    Ok(())
}

fn version_three_workspace() -> Result<Workspace, Box<dyn Error>> {
    let workspace = Workspace::new()?;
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
    for migration in [
        include_str!("../../migrations/0001_replica_inputs.sql"),
        include_str!("../../migrations/0002_operational_tables.sql"),
        include_str!("../../migrations/0003_boards_and_catalog.sql"),
    ] {
        setup
            .batch_execute(migration)
            .map_err(safe("apply a version 3 migration"))?;
    }
    setup
        .execute(
            "INSERT INTO meta (key, value) VALUES ('postgres_schema', '3'), ('store_id', $1)",
            &[&StoreId::new().to_string()],
        )
        .map_err(safe("write version 3 metadata"))?;
    setup.commit().map_err(safe("commit version 3 setup"))?;
    workspace.grant_runtime_access()?;
    Ok(workspace)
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
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    seed_slug_owner(&mut runtime, schema)?;
    runtime
        .batch_execute(&format!(
            "INSERT INTO {schema}.board_aliases VALUES ('CURRENT', 'board_a')"
        ))
        .map_err(safe("insert a version 3 same-board alias"))?;
    let before = slug_rows(&mut runtime, schema)?;
    let mut expected_meta = meta(&mut runtime, schema)?;
    expected_meta.insert("postgres_schema".into(), "4".into());

    migrate(&mut migrator, schema)?;
    assert!(
        meta(&mut runtime, schema)? == expected_meta,
        "the version 3 upgrade did not change only the PostgreSQL version"
    );
    assert!(
        slug_rows(&mut runtime, schema)? == before,
        "the version 3 upgrade changed existing slug rows"
    );
    assert!(
        sqlstate(insert_board(&mut runtime, schema, "board_b", "OLD")).as_deref()
            == Some(SLUG_RESERVED),
        "the version 3 upgrade did not protect an existing alias"
    );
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

    let result = migrate(&mut migrator, schema);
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
fn concurrent_migrators_with_repeatable_read_defaults_serialize() -> TestResult {
    let workspace = Workspace::new()?;
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let mut client = workspace.migrator()?;
        client
            .batch_execute("SET default_transaction_isolation = 'repeatable read'")
            .map_err(safe("set the default isolation level"))?;
        let pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .map_err(safe("identify a migrator session"))?
            .try_get(0)
            .map_err(safe("read the migrator session id"))?;
        sessions.push((client, pid));
    }
    let mut holder = workspace.migrator()?;
    let mut observer = workspace.admin()?;
    let schema = workspace.schema.as_str();
    thread::scope(|scope| -> TestResult {
        let mut guard = holder
            .transaction()
            .map_err(safe("start the lock holder"))?;
        guard
            .batch_execute(&format!(
                "LOCK TABLE {schema}.migration_lock IN EXCLUSIVE MODE"
            ))
            .map_err(safe("hold the migration lock"))?;
        let (pids, workers): (Vec<_>, Vec<_>) = sessions
            .into_iter()
            .map(|(mut client, pid)| (pid, scope.spawn(move || migrate(&mut client, schema))))
            .unzip();
        let deadline = Instant::now() + Duration::from_secs(3);
        let both_waited = loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT bool_and(cardinality(pg_blocking_pids(pid)) > 0) \
                     FROM unnest($1::int[]) AS pid",
                    &[&pids],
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
            assert!(result.is_ok(), "a concurrent migration failed");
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
fn a_contended_migration_times_out_and_can_retry() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = workspace.schema.as_str();
    let mut holder = workspace.migrator()?;
    let mut waiter = workspace.migrator()?;
    waiter
        .batch_execute("SET statement_timeout = '10s'")
        .map_err(safe("bound the contention test"))?;
    let mut guard = holder
        .transaction()
        .map_err(safe("start the lock holder"))?;
    guard
        .batch_execute(&format!(
            "LOCK TABLE {schema}.migration_lock IN EXCLUSIVE MODE"
        ))
        .map_err(safe("hold the migration lock"))?;
    assert!(
        migrate(&mut waiter, schema) == Err(MigrateError::LockTimeout),
        "a contended migration must return a retryable lock error"
    );
    guard.commit().map_err(safe("release the migration lock"))?;
    assert!(
        tables(&mut waiter, schema)?.is_empty(),
        "a timed out migration wrote tables"
    );
    migrate(&mut waiter, schema)?;
    Ok(())
}

#[test]
fn a_newer_schema_version_is_refused_and_left_unchanged() -> TestResult {
    let workspace = migrated()?;
    let mut migrator = workspace.migrator()?;
    migrator
        .execute(
            &format!(
                "UPDATE {}.meta SET value = '5' WHERE key = 'postgres_schema'",
                workspace.schema
            ),
            &[],
        )
        .map_err(safe("set version 5"))?;
    let before = meta(&mut migrator, &workspace.schema)?;
    let result = migrate(&mut migrator, &workspace.schema);
    assert!(
        result == Err(MigrateError::Newer { found: 5 }),
        "migration did not refuse the newer version"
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
    let mut runtime = workspace.runtime()?;
    let result = migrate(&mut runtime, &workspace.schema);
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
    let result = migrate(&mut workspace.runtime()?, &workspace.schema);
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
        migrate(&mut target.migrator()?, schema)?;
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
    migrate(&mut postgres, &workspace.schema)?;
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
// deferral), the indexes (name or constraint, uniqueness, keys with order,
// predicate), the checks and the trigger count.

/// `(SQLite, PostgreSQL)` text pairs, after [`norm`], that state the same
/// rule in each dialect. Both sides are read live, so a change on either side
/// still fails.
const EQUIVALENT: &[(&str, &str)] = &[
    ("lengthtoken_sha256=32", "octet_lengthtoken_sha256=32"),
    (
        "surfaceisnullorsurfacein'cli','web','mcp','hook','api'",
        "surfaceisnullorsurface=anyarray['cli','web','mcp','hook','api']",
    ),
    ("redactedin0,1", "redacted=anyarray[0,1]"),
    (
        "lanein'immediate','digest'",
        "lane=anyarray['immediate','digest']",
    ),
    (
        "statein'pending','retrying','in_flight'",
        "state=anyarray['pending','retrying','in_flight']",
    ),
    (
        "json_extractdata,'$.data.message.ref.item'",
        "data#>>'{data,message,ref,item}'",
    ),
    ("rolein'admin','member'", "role=anyarray['admin','member']"),
    (
        "levelin'new','all','none'",
        "level=anyarray['new','all','none']",
    ),
    ("kindin'task','project'", "kind=anyarray['task','project']"),
];

/// SQLite `INTEGER PRIMARY KEY AUTOINCREMENT` columns that are PostgreSQL
/// identity columns. `events.seq` is not one: the writer assigns it, so a
/// rollback leaves no gap.
const IDENTITY: &[(&str, &str)] = &[("messages", "seq"), ("deliveries", "seq")];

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

/// Lowercase SQL syntax without casts, white space, parentheses or identifier
/// quotes. Preserve single-quoted literals, including doubled quotes.
fn norm(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if c == '\'' {
            quoted = !quoted;
            out.push(c);
        } else if quoted {
            out.push(c);
        } else if c == ':' && chars.peek() == Some(&':') {
            chars.next();
            while chars
                .peek()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                chars.next();
            }
            // An array type ends in `[]`. A lone `]` closes an ARRAY literal,
            // so it stays.
            let mut rest = chars.clone();
            if rest.next() == Some('[') && rest.next() == Some(']') {
                chars = rest;
            }
        } else if !c.is_whitespace() && !matches!(c, '(' | ')' | '"') {
            out.extend(c.to_lowercase());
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

fn column_line(
    name: &str,
    kind: &str,
    nullness: &str,
    default: &str,
    identity: bool,
    collation: &str,
) -> String {
    let default = as_sqlite(default);
    format!("{name} {kind} {nullness} default={default} identity={identity} collation={collation}")
}

/// One index key in a common form: normalized, with ` desc` kept.
fn index_key(text: &str) -> String {
    let (base, order) = text
        .strip_suffix(" desc")
        .map_or((text, ""), |base| (base, " desc"));
    format!("{}{order}", as_sqlite(base))
}

fn index_line(label: &str, unique: bool, keys: &[String], predicate: &str) -> String {
    let (keys, predicate) = (keys.join(","), as_sqlite(predicate));
    format!("{label} unique={unique} keys={keys} where={predicate}")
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

/// The text inside the parentheses that start at or after `from`, and the
/// index after the closing one.
fn parenthesized(sql: &str, from: usize) -> Option<(&str, usize)> {
    let open = from + sql[from..].find('(')?;
    let (mut depth, mut quoted) = (0_u32, false);
    for (offset, c) in sql[open..].char_indices() {
        match c {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    let close = open + offset;
                    return Some((&sql[open + 1..close], close + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// The bodies of the `CHECK (...)` clauses of a SQLite table.
fn sqlite_checks(sql: &str) -> Vec<String> {
    let upper = sql.to_ascii_uppercase();
    let (mut checks, mut from) = (Vec::new(), 0);
    while let Some(at) = upper[from..].find("CHECK") {
        let Some((body, next)) = parenthesized(sql, from + at + "CHECK".len()) else {
            break;
        };
        checks.push(as_sqlite(body));
        from = next;
    }
    sorted(checks)
}

/// Tokens of the SQLite table text, excluding SQL comments and white space.
fn sqlite_ddl_tokens(mut sql: &str) -> impl Iterator<Item = &str> {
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
            let word = |character: char| character.is_alphanumeric() || character == '_';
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
                '[' => sql.find(']')? + 1,
                _ if word(head) => sql.find(|character| !word(character)).unwrap_or(sql.len()),
                _ => head.len_utf8(),
            };
            let (token, rest) = sql.split_at(end);
            sql = rest;
            return Some(token);
        }
    })
}

/// The collation of each SQLite column. Read only top-level clauses and
/// ignore commas and keywords inside quoted tokens and nested expressions.
fn sqlite_column_collations(sql: &str) -> Option<BTreeMap<String, String>> {
    let tokens = sqlite_ddl_tokens(sql)
        .skip_while(|&token| token != "(")
        .skip(1);
    let mut collations = BTreeMap::new();
    let mut words = Vec::new();
    let mut depth = 0;
    let unquote = |word: &str| word.trim_matches(['"', '`', '[', ']', '\'']).to_owned();
    for token in tokens {
        match token {
            "(" => depth += 1,
            ")" if depth > 0 => depth -= 1,
            "," | ")" if depth == 0 => {
                if let Some((name, clauses)) = words.split_first() {
                    let declared = clauses
                        .windows(2)
                        .rev()
                        .find(|pair: &&[&str]| pair[0].eq_ignore_ascii_case("COLLATE"))
                        .map_or("BINARY", |pair| pair[1]);
                    collations.insert(
                        unquote(name).to_ascii_lowercase(),
                        unquote(declared).to_ascii_uppercase(),
                    );
                }
                if token == ")" {
                    return Some(collations);
                }
                words.clear();
            }
            _ if depth == 0 => words.push(token),
            _ => (),
        }
    }
    None
}

/// The SQLite facts of `table`, and the names of its named indexes.
fn sqlite_facts(
    db: &rusqlite::Connection,
    table: &str,
) -> Result<(Facts, BTreeSet<String>), Box<dyn Error>> {
    let sql: String = db.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    let collations = sqlite_column_collations(&sql).ok_or("invalid SQLite table declaration")?;
    let mut facts = Facts::new();

    let mut columns = Vec::new();
    for row in sqlite_rows(
        db,
        "SELECT name, upper(type), \
                CASE WHEN \"notnull\" OR pk > 0 THEN 'not null' ELSE 'null' END, \
                coalesce(dflt_value, '') \
         FROM pragma_table_xinfo(?1) WHERE hidden = 0 ORDER BY cid",
        table,
    )? {
        let kind = match row[1].as_str() {
            "TEXT" => "text",
            "INTEGER" => "bigint",
            "BLOB" => "bytea",
            _ => return Err("unmapped SQLite column type".into()),
        };
        let declared = collations
            .get(&row[0].to_ascii_lowercase())
            .ok_or("missing SQLite column declaration")?;
        let nocase = matches!(
            (table, row[0].as_str()),
            ("agents" | "statuses", "name") | ("boards" | "board_aliases", "slug")
        );
        let collation = match (kind, declared.as_str(), nocase) {
            ("text", "NOCASE", true) | ("text", "BINARY", false) => "C",
            (_, "BINARY", false) => "",
            (_, other, _) => other,
        };
        // SQLite lets a non-integer primary key hold NULL. PostgreSQL does
        // not, and the store never writes one.
        let identity = IDENTITY.iter().any(|&(t, c)| t == table && c == row[0]);
        columns.push(column_line(
            &row[0], kind, &row[2], &row[3], identity, collation,
        ));
    }
    facts.insert("columns", columns);

    let primary = "SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk";
    facts.insert(
        "primary key",
        vec![sqlite_rows(db, primary, table)?.concat().join(",")],
    );

    // SQLite reports no deferral per key, so the table text decides it.
    let deferral = if sql.to_ascii_uppercase().contains("DEFERRABLE") {
        "deferrable"
    } else {
        "immediate"
    };
    let keys = sqlite_rows(
        db,
        "SELECT group_concat(\"from\", ','), \"table\", group_concat(\"to\", ','), \
                on_update, on_delete \
         FROM (SELECT * FROM pragma_foreign_key_list(?1) ORDER BY id, seq) GROUP BY id",
        table,
    )?;
    let keys = keys
        .iter()
        .map(|row| format!("{} {deferral}", row.join(" ")));
    facts.insert("foreign keys", sorted(keys.collect()));

    let mut named = BTreeSet::new();
    let mut indexes = Vec::new();
    for row in sqlite_rows(
        db,
        "SELECT il.name, CAST(il.\"unique\" AS TEXT), il.origin, coalesce(m.sql, '') \
         FROM pragma_index_list(?1) AS il \
         LEFT JOIN sqlite_master AS m ON m.type = 'index' AND m.name = il.name",
        table,
    )? {
        let (name, index_sql) = (&row[0], &row[3]);
        let upper = index_sql.to_ascii_uppercase();
        // The key list as written, for an expression key.
        let written = upper
            .find(" ON ")
            .and_then(|on| parenthesized(index_sql, on))
            .map_or("", |(list, _)| list);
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
        for key in &rows {
            let base = match (key[0].as_str(), key[3].as_str()) {
                // shortcut: an expression key is read from the written list,
                // so only a one-key expression index is supported. Another
                // shape fails this test; split the list when one appears.
                ("-2", _) if rows.len() == 1 => written.to_owned(),
                ("-2", _) => return Err(format!("unsupported expression index {name}").into()),
                (_, "NOCASE") => format!("lower({} COLLATE \"C\")", key[1]),
                _ => key[1].clone(),
            };
            let order = if key[2] == "1" { " desc" } else { "" };
            keys.push(index_key(&format!("{base}{order}")));
        }
        let predicate = upper
            .rfind(" WHERE ")
            .map_or("", |at| &index_sql[at + " WHERE ".len()..]);
        let label = if row[2] == "c" {
            named.insert(name.clone());
            name.as_str()
        } else {
            "(constraint)"
        };
        indexes.push(index_line(label, row[1] == "1", &keys, predicate));
    }
    facts.insert("indexes", sorted(indexes));

    facts.insert("checks", sqlite_checks(&sql));
    let triggers = "SELECT CAST(count(*) AS TEXT) FROM sqlite_master \
                    WHERE type = 'trigger' AND tbl_name = ?1";
    facts.insert("triggers", sqlite_rows(db, triggers, table)?.concat());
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
            "SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2",
            &[&schema, &table],
        )
        .map_err(safe("find the table"))?
        .try_get(0)
        .map_err(safe("read the table id"))?;
    let mut facts = Facts::new();

    let columns = postgres_rows(
        client,
        "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), \
                CASE WHEN a.attnotnull THEN 'not null' ELSE 'null' END, \
                coalesce(pg_get_expr(d.adbin, d.adrelid), ''), \
                (a.attidentity <> '')::text, coalesce(co.collname::text, '') \
         FROM pg_attribute a \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         LEFT JOIN pg_collation co ON co.oid = a.attcollation \
         WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        relation,
    )?;
    let columns = columns.iter().map(|row| {
        let identity = row[4] == "true";
        column_line(&row[0], &row[1], &row[2], &row[3], identity, &row[5])
    });
    facts.insert("columns", columns.collect());

    let primary = postgres_rows(
        client,
        "SELECT a.attname::text FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indrelid = $1 AND i.indisprimary ORDER BY k.ord",
        relation,
    )?;
    facts.insert("primary key", vec![primary.concat().join(",")]);

    let keys = postgres_rows(
        client,
        "WITH action(code, name) AS (VALUES ('a'::\"char\", 'NO ACTION'), ('r', 'RESTRICT'), \
                 ('c', 'CASCADE'), ('n', 'SET NULL'), ('d', 'SET DEFAULT')) \
         SELECT array_to_string(ARRAY(SELECT a.attname::text \
                    FROM unnest(c.conkey) WITH ORDINALITY AS k(n, ord) \
                    JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n \
                    ORDER BY k.ord), ','), \
                t.relname::text, \
                array_to_string(ARRAY(SELECT a.attname::text \
                    FROM unnest(c.confkey) WITH ORDINALITY AS k(n, ord) \
                    JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n \
                    ORDER BY k.ord), ','), \
                coalesce((SELECT name FROM action WHERE code = c.confupdtype), 'unknown'), \
                coalesce((SELECT name FROM action WHERE code = c.confdeltype), 'unknown'), \
                CASE WHEN c.condeferrable THEN 'deferrable' ELSE 'immediate' END \
         FROM pg_constraint c JOIN pg_class t ON t.oid = c.confrelid \
         WHERE c.conrelid = $1 AND c.contype = 'f'",
        relation,
    )?;
    facts.insert(
        "foreign keys",
        sorted(keys.iter().map(|row| row.join(" ")).collect()),
    );

    let indexes = postgres_rows(
        client,
        "SELECT c.relname::text, i.indisunique::text, \
                coalesce(pg_get_expr(i.indpred, i.indrelid), ''), \
                array_to_string(ARRAY( \
                    SELECT coalesce(a.attname::text, pg_get_indexdef(i.indexrelid, k, true)) \
                           || CASE WHEN (i.indoption[k - 1] & 1) = 1 THEN ' desc' ELSE '' END \
                    FROM generate_series(1, i.indnkeyatts) AS k \
                    LEFT JOIN pg_attribute a ON a.attrelid = i.indrelid \
                         AND a.attnum = i.indkey[k - 1] AND a.attnum <> 0 \
                    ORDER BY k), '|') \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid \
         WHERE i.indrelid = $1 AND NOT i.indisprimary",
        relation,
    )?;
    let indexes = indexes.iter().map(|row| {
        let label = if named.contains(&row[0]) {
            row[0].as_str()
        } else {
            "(constraint)"
        };
        let keys: Vec<String> = row[3].split('|').map(index_key).collect();
        index_line(label, row[1] == "true", &keys, &row[2])
    });
    facts.insert("indexes", sorted(indexes.collect()));

    let checks = postgres_rows(
        client,
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conrelid = $1 AND contype = 'c'",
        relation,
    )?;
    let checks = checks.concat().into_iter().map(|text| {
        let text = norm(&text);
        as_sqlite(text.strip_prefix("check").unwrap_or(&text))
    });
    facts.insert("checks", sorted(checks.collect()));

    let triggers = postgres_rows(
        client,
        "SELECT count(*)::text FROM pg_trigger WHERE tgrelid = $1 AND NOT tgisinternal",
        relation,
    )?;
    facts.insert("triggers", triggers.concat());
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
fn the_ported_tables_match_the_live_sqlite_schema() -> TestResult {
    let workspace = migrated()?;
    let mut admin = workspace.admin()?;
    let (sqlite, _directory) = live_sqlite()?;
    for table in PORTED {
        let (expected, named) = sqlite_facts(&sqlite, table)?;
        let actual = postgres_facts(&mut admin, &workspace.schema, table, &named)?;
        // Full equality. The message names only constants and local data.
        assert!(
            actual == expected,
            "PostgreSQL table {table} differs from SQLite in: {}",
            differing_kinds(&actual, &expected)
        );
    }
    Ok(())
}
