//! The PostgreSQL schema migrations of one workspace schema.
//!
//! The migrator role runs them. It owns the workspace schema. The runtime
//! role has no DDL privilege, so it cannot migrate. PostgreSQL migrations
//! have their own numbers, separate from SQLite's, in merge order.

use std::fmt;

use board_core::StoreId;
use postgres::{Client, IsolationLevel, error::SqlState};

/// The migrations, in order. The number is the schema version after it.
const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("../migrations/0001_replica_inputs.sql"))];

/// The schema version this code writes and reads.
pub const CURRENT_VERSION: i64 = 1;

/// The `meta` key of the PostgreSQL schema version.
const VERSION_KEY: &str = "postgres_schema";

/// An error returned by the migrator. Errors before commit leave the schema
/// unchanged. A commit error has an unknown outcome. Reconnect and retry the
/// idempotent migration after a commit error.
///
/// It holds only checked data. It keeps no driver error, server message or
/// connection setting, so `Display`, `Debug` and the error chain cannot
/// show one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateError {
    /// The workspace schema name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// The caller already has an open transaction.
    TransactionActive,
    /// The database server encoding is not UTF8.
    UnsupportedEncoding,
    /// The workspace schema does not exist.
    SchemaMissing,
    /// The session cannot use the workspace schema as its current schema.
    SchemaNotCurrent,
    /// A lock wait timed out. The caller can retry the migration.
    LockTimeout,
    /// The schema is at a version this code does not know.
    Newer {
        /// The version in the schema.
        found: i64,
    },
    /// `meta` exists but has no valid version row.
    VersionUnreadable,
    /// A database error.
    Database {
        /// The SQLSTATE, only when the code has the protocol's form.
        sqlstate: Option<String>,
    },
    /// The client could not confirm that the transaction committed.
    CommitOutcomeUnknown {
        /// The SQLSTATE, only when the code has the protocol's form.
        sqlstate: Option<String>,
    },
}

impl fmt::Display for MigrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchemaName => f.write_str("the workspace schema name is not valid"),
            Self::TransactionActive => {
                f.write_str("cannot run migrations inside an open transaction")
            }
            Self::UnsupportedEncoding => f.write_str("the database encoding must be UTF8"),
            Self::SchemaMissing => f.write_str("the workspace schema does not exist"),
            Self::SchemaNotCurrent => {
                f.write_str("the session cannot use the workspace schema as its current schema")
            }
            Self::LockTimeout => f.write_str("migration lock wait timed out; retry the migration"),
            Self::Newer { found } => write!(
                f,
                "the workspace schema is at version {found}, newer than {CURRENT_VERSION}"
            ),
            Self::VersionUnreadable => f.write_str("the workspace schema version is unreadable"),
            Self::Database {
                sqlstate: Some(code),
            } => write!(f, "database error (SQLSTATE {code})"),
            Self::Database { sqlstate: None } => f.write_str("database error"),
            Self::CommitOutcomeUnknown { sqlstate } => {
                f.write_str("migration commit outcome is unknown")?;
                if let Some(code) = sqlstate {
                    write!(f, " (SQLSTATE {code})")?;
                }
                f.write_str(". Reconnect and retry the migration")
            }
        }
    }
}

// No `source`: the driver error is dropped on purpose (see the type's doc).
impl std::error::Error for MigrateError {}

impl From<postgres::Error> for MigrateError {
    fn from(error: postgres::Error) -> Self {
        if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) {
            return Self::LockTimeout;
        }
        Self::Database {
            sqlstate: checked_sqlstate(&error),
        }
    }
}

/// The server sends the code. Keep it only if it has the protocol's form.
fn checked_sqlstate(error: &postgres::Error) -> Option<String> {
    error
        .code()
        .map(SqlState::code)
        .filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte.is_ascii_uppercase())
        })
        .map(str::to_owned)
}

/// Brings the workspace schema `schema` to [`CURRENT_VERSION`] in one
/// transaction. A fresh schema also gets its `store_id`. A schema at the
/// current version is left unchanged.
///
/// The client must not have an open transaction. The database must use UTF8
/// encoding. Provision the schema with an empty `migration_lock` table owned
/// by the migrator. Do not grant any privileges on that table to runtime roles
/// or `PUBLIC`. A lock wait can return [`MigrateError::LockTimeout`].
pub fn migrate(client: &mut Client, schema: &str) -> Result<(), MigrateError> {
    if !valid_schema_name(schema) {
        return Err(MigrateError::InvalidSchemaName);
    }
    match client.batch_execute("SAVEPOINT _fb_migrate_tx_check") {
        Ok(()) => {
            client.batch_execute("RELEASE SAVEPOINT _fb_migrate_tx_check")?;
            return Err(MigrateError::TransactionActive);
        }
        Err(error) if error.code() == Some(&SqlState::NO_ACTIVE_SQL_TRANSACTION) => (),
        Err(error) if error.code() == Some(&SqlState::IN_FAILED_SQL_TRANSACTION) => {
            return Err(MigrateError::TransactionActive);
        }
        Err(error) => return Err(error.into()),
    }
    let mut transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()?;
    let utf8: bool = transaction
        .query_one(
            "SELECT pg_catalog.current_setting('server_encoding') = 'UTF8'",
            &[],
        )?
        .try_get(0)?;
    if !utf8 {
        return Err(MigrateError::UnsupportedEncoding);
    }
    transaction.batch_execute("SET LOCAL lock_timeout = '5s'")?;
    let exists: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)",
            &[&schema],
        )?
        .try_get(0)?;
    if !exists {
        return Err(MigrateError::SchemaMissing);
    }
    // The migration SQL names no schema, so it lands in the first schema on
    // the path. `pg_temp` goes last, so a temporary table cannot shadow a
    // workspace table. The name is checked above, so quoting it is safe.
    transaction.batch_execute(&format!(
        "SET LOCAL search_path TO \"{schema}\", pg_catalog, pg_temp"
    ))?;
    let current: Option<String> = transaction
        .query_one("SELECT pg_catalog.current_schema()::text", &[])?
        .try_get(0)?;
    if current.as_deref() != Some(schema) {
        return Err(MigrateError::SchemaNotCurrent);
    }
    transaction.batch_execute(&format!(
        "LOCK TABLE ONLY \"{schema}\".migration_lock IN EXCLUSIVE MODE"
    ))?;

    // Every catalog read and `meta` write names the workspace schema.
    let meta = format!("\"{schema}\".meta");
    let has_meta: bool = transaction
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = 'meta' AND c.relkind = 'r')",
            &[&schema],
        )?
        .try_get(0)?;
    let version = if has_meta {
        let row = transaction.query_opt(
            &format!("SELECT value FROM {meta} WHERE key = $1"),
            &[&VERSION_KEY],
        )?;
        row.and_then(|row| row.try_get::<_, String>(0).ok())
            .and_then(|value| value.parse::<i64>().ok())
            .ok_or(MigrateError::VersionUnreadable)?
    } else {
        0
    };
    if version > CURRENT_VERSION {
        return Err(MigrateError::Newer { found: version });
    }
    for (to, sql) in MIGRATIONS.iter().filter(|(to, _)| *to > version) {
        transaction.batch_execute(sql)?;
        transaction.execute(
            &format!(
                "INSERT INTO {meta} (key, value) VALUES ($1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
            ),
            &[&VERSION_KEY, &to.to_string()],
        )?;
    }
    if version == 0 {
        transaction.execute(
            &format!("INSERT INTO {meta} (key, value) VALUES ('store_id', $1)"),
            &[&StoreId::new().to_string()],
        )?;
    }
    transaction
        .commit()
        .map_err(|error| MigrateError::CommitOutcomeUnknown {
            sqlstate: checked_sqlstate(&error),
        })
}

/// A plain lowercase identifier that needs no escape inside double quotes.
fn valid_schema_name(schema: &str) -> bool {
    let mut chars = schema.chars();
    chars.next().is_some_and(|first| first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && schema.len() <= 63
}
