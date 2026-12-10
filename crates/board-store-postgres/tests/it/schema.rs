//! The checks of PostgreSQL migration 0001: a clean install, the refusal of
//! a newer version, the role isolation of a workspace, and live parity with
//! the SQLite schema of the same tables.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
};

use board_core::StoreId;
use board_store_postgres::{
    CURRENT_VERSION, MigrateError, RuntimeOpenError, migrate, open_runtime,
};
use postgres::Client;

use crate::{
    fixture::{Workspace, sqlstate},
    harness::{TestResult, safe},
};

/// The tables that PostgreSQL migration 0001 ports from SQLite schema 43.
const PORTED: [&str; 5] = ["agents", "events", "inbox_events", "messages", "meta"];

const INSUFFICIENT_PRIVILEGE: &str = "SQLSTATE 42501";
const UNDEFINED_TABLE: &str = "SQLSTATE 42P01";
const UNIQUE_VIOLATION: &str = "SQLSTATE 23505";

/// A new workspace at the current version.
fn migrated() -> Result<Workspace, Box<dyn Error>> {
    let workspace = Workspace::new()?;
    migrate(&mut workspace.migrator()?, &workspace.schema)?;
    Ok(workspace)
}

/// The `meta` rows of `schema`.
fn meta(client: &mut Client, schema: &str) -> Result<BTreeMap<String, String>, String> {
    let rows = client
        .query(&format!("SELECT key, value FROM {schema}.meta"), &[])
        .map_err(safe("read meta"))?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// The table names of `schema`, sorted.
fn tables(client: &mut Client, schema: &str) -> Result<Vec<String>, String> {
    let rows = client
        .query(
            "SELECT tablename::text FROM pg_tables WHERE schemaname = $1 ORDER BY 1",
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
fn a_fresh_workspace_migrates_once_and_keeps_its_store_id() -> TestResult {
    let workspace = Workspace::new()?;
    let mut migrator = workspace.migrator()?;
    migrate(&mut migrator, &workspace.schema)?;
    let first = meta(&mut migrator, &workspace.schema)?;
    assert_eq!(CURRENT_VERSION, 1);
    assert!(
        first.get("postgres_schema").map(String::as_str) == Some("1"),
        "meta does not record PostgreSQL schema version 1"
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
    assert_eq!(first.len(), 3, "meta has more rows than expected");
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
fn a_newer_schema_version_is_refused_and_left_unchanged() -> TestResult {
    let workspace = migrated()?;
    let mut migrator = workspace.migrator()?;
    migrator
        .execute(
            &format!(
                "UPDATE {}.meta SET value = '2' WHERE key = 'postgres_schema'",
                workspace.schema
            ),
            &[],
        )
        .map_err(safe("set version 2"))?;
    let before = meta(&mut migrator, &workspace.schema)?;
    let result = migrate(&mut migrator, &workspace.schema);
    // The error holds only checked data, so its Debug text is safe to show.
    assert_eq!(result, Err(MigrateError::Newer { found: 2 }));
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
    assert_eq!(
        open_runtime(&mut runtime, &workspace.schema),
        Err(RuntimeOpenError::MetadataUnreadable),
    );
    let result = migrate(&mut runtime, &workspace.schema);
    let denied = MigrateError::Database {
        sqlstate: Some("42501".to_owned()),
    };
    assert_eq!(result, Err(denied));
    assert_eq!(
        tables(&mut workspace.admin()?, &workspace.schema)?.len(),
        0,
        "the workspace schema must have no tables"
    );
    Ok(())
}

#[test]
fn runtime_open_reads_the_explicit_workspace_without_changing_the_session() -> TestResult {
    let workspace = migrated()?;
    let other = migrated()?;
    let mut runtime = workspace.runtime()?;
    let expected: StoreId = meta(&mut workspace.migrator()?, &workspace.schema)?
        .remove("store_id")
        .ok_or("no store_id")?
        .parse()
        .map_err(|_| "store_id is not a valid store id")?;
    runtime
        .batch_execute("SET search_path TO pg_catalog; SET default_transaction_read_only TO on")
        .map_err(safe("configure read-only runtime session"))?;
    assert_eq!(open_runtime(&mut runtime, &workspace.schema), Ok(expected));
    let path: String = runtime
        .query_one("SHOW search_path", &[])
        .map_err(safe("read search path after open"))?
        .try_get(0)
        .map_err(safe("decode search path"))?;
    assert_eq!(path, "pg_catalog");
    assert_eq!(
        open_runtime(&mut workspace.runtime()?, &workspace.schema),
        Ok(expected),
    );
    runtime
        .batch_execute(&format!("SET search_path TO {}", workspace.schema))
        .map_err(safe("set search path to the runtime workspace"))?;
    assert_eq!(
        open_runtime(&mut runtime, &other.schema),
        Err(RuntimeOpenError::MetadataUnreadable),
    );
    let nonexistent = format!("{}_missing", workspace.schema);
    let missing =
        open_runtime(&mut runtime, &nonexistent).expect_err("a missing schema was accepted");
    assert_eq!(missing, RuntimeOpenError::MetadataUnreadable);
    assert!(!format!("{missing:?} {missing}").contains(&nonexistent));
    assert!(missing.source().is_none());
    assert_eq!(
        open_runtime(&mut runtime, "not_a_schema\""),
        Err(RuntimeOpenError::InvalidSchemaName),
    );
    Ok(())
}

#[test]
fn runtime_open_refuses_noncurrent_or_invalid_metadata() -> TestResult {
    use RuntimeOpenError::{MetadataUnreadable, VersionMismatch};

    let workspace = migrated()?;
    let mut migrator = workspace.migrator()?;
    let mut runtime = workspace.runtime()?;
    let schema = &workspace.schema;
    let original = meta(&mut migrator, schema)?;
    let older = (CURRENT_VERSION - 1).to_string();
    let newer = (CURRENT_VERSION + 1).to_string();
    let upsert = format!(
        "INSERT INTO {schema}.meta (key, value) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
    );
    for (key, value, error) in [
        ("postgres_schema", Some(older.as_str()), VersionMismatch),
        ("postgres_schema", Some(newer.as_str()), VersionMismatch),
        ("postgres_schema", Some("not a version"), MetadataUnreadable),
        ("postgres_schema", None, MetadataUnreadable),
        ("store_id", Some("not a store id"), MetadataUnreadable),
        ("store_id", None, MetadataUnreadable),
    ] {
        if let Some(value) = value {
            migrator.execute(&upsert, &[&key, &value])
        } else {
            migrator.execute(
                &format!("DELETE FROM {schema}.meta WHERE key = $1"),
                &[&key],
            )
        }
        .map_err(safe("alter runtime metadata fixture"))?;
        let before = meta(&mut migrator, schema)?;
        assert_eq!(open_runtime(&mut runtime, schema), Err(error));
        assert!(meta(&mut migrator, schema)? == before, "open changed meta");
        migrator
            .execute(
                &upsert,
                &[&key, &original.get(key).ok_or("no metadata key")?],
            )
            .map_err(safe("restore runtime metadata fixture"))?;
    }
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
    assert_eq!(result, Err(MigrateError::SchemaNotCurrent));
    assert_eq!(
        tables(&mut workspace.admin()?, &workspace.schema)?.len(),
        0,
        "the workspace schema must have no tables"
    );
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

    // The other workspace: no read and no write.
    let read = runtime.query(&format!("SELECT count(*) FROM {other}.meta"), &[]);
    assert_eq!(sqlstate(read).as_deref(), Some(INSUFFICIENT_PRIVILEGE));
    let write = runtime.execute(&insert_agent(other, "agent_x", "Xavier", 2), &[]);
    assert_eq!(sqlstate(write).as_deref(), Some(INSUFFICIENT_PRIVILEGE));

    // No DDL, also in its own workspace.
    for ddl in [
        format!("CREATE TABLE {own}.extra (id bigint)"),
        format!("ALTER TABLE {own}.meta ADD COLUMN extra bigint"),
        format!("DROP TABLE {own}.events"),
        format!("TRUNCATE {own}.events"),
    ] {
        assert_eq!(
            sqlstate(runtime.batch_execute(&ddl)).as_deref(),
            Some(INSUFFICIENT_PRIVILEGE),
            "{ddl}"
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
        assert_eq!(
            sqlstate(result).as_deref(),
            Some(UNDEFINED_TABLE),
            "{table}"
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
    assert_eq!(sqlstate(folded).as_deref(), Some(UNIQUE_VIOLATION));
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
        "json_extractdata,'$.data.message.ref.item'",
        "data#>>'{data,message,ref,item}'",
    ),
];

/// SQLite `INTEGER PRIMARY KEY AUTOINCREMENT` columns that are PostgreSQL
/// identity columns. `events.seq` is not one: the writer assigns it, so a
/// rollback leaves no gap.
const IDENTITY: &[(&str, &str)] = &[("messages", "seq")];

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

/// Lowercase, without casts, white space, parentheses and double quotes.
fn norm(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::new();
    let mut chars = lower.chars().peekable();
    while let Some(c) = chars.next() {
        if c == ':' && chars.peek() == Some(&':') {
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
            out.push(c);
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
        let (kind, collation) = match row[1].as_str() {
            "TEXT" => ("text", "C"),
            "INTEGER" => ("bigint", ""),
            "BLOB" => ("bytea", ""),
            other => return Err(format!("unmapped SQLite type {other} in {table}").into()),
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
         LEFT JOIN sqlite_master AS m ON m.type = 'index' AND m.name = il.name \
         WHERE il.origin <> 'pk'",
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
fn the_ported_tables_match_the_live_sqlite_schema() -> TestResult {
    let workspace = migrated()?;
    let mut admin = workspace.admin()?;
    let (sqlite, _directory) = live_sqlite()?;
    let version: i64 = sqlite.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for table in PORTED {
        let (expected, named) = sqlite_facts(&sqlite, table)?;
        let actual = postgres_facts(&mut admin, &workspace.schema, table, &named)?;
        // Full equality. The message names only constants and local data.
        assert!(
            actual == expected,
            "PostgreSQL table {table} differs from SQLite schema {version} in: {}",
            differing_kinds(&actual, &expected)
        );
    }
    Ok(())
}
