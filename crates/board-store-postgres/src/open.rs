//! Read-only runtime validation of an already provisioned workspace.

use std::fmt;

use board_core::StoreId;
use bytes::BytesMut;
use postgres::{
    Client, IsolationLevel, Row, Transaction,
    error::SqlState,
    types::{Format, IsNull, ToSql, Type},
};

use crate::migrate::{
    CURRENT_VERSION, MigrateError, SCHEMA_FACTS, check_server_settings, lock_runtime_tables,
    read_version, set_verifier_settings, valid_schema_name, verify_schema,
};

/// A bind value whose `Debug` shows no value.
pub(crate) struct Hidden<'p>(pub(crate) &'p (dyn ToSql + Sync));

impl std::fmt::Debug for Hidden<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<hidden>")
    }
}

impl ToSql for Hidden<'_> {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> ToSqlResult {
        self.0.to_sql_checked(ty, out)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn to_sql_checked(&self, ty: &Type, out: &mut BytesMut) -> ToSqlResult {
        self.0.to_sql_checked(ty, out)
    }
    fn encode_format(&self, ty: &Type) -> Format {
        self.0.encode_format(ty)
    }
}

type ToSqlResult = std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>>;

pub(crate) const LOG_SETTINGS: &str = "SELECT name, setting, source FROM pg_catalog.pg_settings \
    WHERE name IN ('log_parameter_max_length', 'log_parameter_max_length_on_error', \
    'debug_print_plan', 'auto_explain.log_min_duration', 'auto_explain.log_parameter_max_length')";

pub(crate) fn logging_is_safe(rows: &[Row]) -> Result<bool, postgres::Error> {
    let settings = rows
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect::<Result<Vec<_>, postgres::Error>>()?;
    Ok(logs_no_bind_values(&settings))
}

/// Whether the server cannot log bind values or plans with them: the
/// parameter limits are 0, plan printing is off, and a loaded `auto_explain`
/// logs no plan. Each of these, except the session's own `_on_error` limit,
/// is pinned for the role, database or session, not in a configuration file
/// that a reload can change.
pub(crate) fn logs_no_bind_values(settings: &[(String, String, String)]) -> bool {
    let pinned = |source: &str| {
        matches!(
            source,
            "user" | "database" | "database user" | "session" | "client" | "command line"
        )
    };
    let has = |wanted: &str| settings.iter().any(|(name, ..)| name == wanted);
    let explain = settings
        .iter()
        .any(|(name, ..)| name.starts_with("auto_explain."));
    has("log_parameter_max_length")
        && has("log_parameter_max_length_on_error")
        && has("debug_print_plan")
        && (!explain || has("auto_explain.log_min_duration"))
        && settings
            .iter()
            .all(|(name, setting, source)| match name.as_str() {
                "log_parameter_max_length_on_error" => setting == "0",
                "log_parameter_max_length" => setting == "0" && pinned(source),
                "debug_print_plan" => setting == "off" && pinned(source),
                "auto_explain.log_min_duration" => setting == "-1" && pinned(source),
                // With no plan logged, `auto_explain`'s own parameter limit is moot.
                _ => true,
            })
}

/// Why a runtime session could not read a current workspace's identity.
///
/// Never contains a driver error, server message or connection setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeOpenError {
    /// The explicit workspace name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// The server is not PostgreSQL 17.
    UnsupportedServerVersion,
    /// The database server encoding is not UTF8.
    UnsupportedEncoding,
    /// The workspace schema does not exist.
    SchemaMissing,
    /// The runtime role cannot use the workspace schema or read its tables.
    PermissionDenied,
    /// A lock wait passed 5 s. The caller can retry.
    LockTimeout,
    /// The workspace is not migrated to the current version. `found` is 0
    /// when the workspace has no metadata table.
    Older {
        /// The version in the schema.
        found: i64,
    },
    /// The schema is at a version this code does not know.
    Newer {
        /// The version in the schema.
        found: i64,
    },
    /// `meta` exists but has no valid version row.
    VersionUnreadable,
    /// The workspace structure or metadata differs from the expected schema.
    SchemaCorrupt,
    /// The workspace has a different `store_id` than the caller expected.
    StoreIdMismatch,
    /// The fence has no lock identity for this workspace schema.
    WorkspaceLockMismatch,
    /// The server can log bind values: `log_parameter_max_length` (a
    /// superuser or database setting) and `log_parameter_max_length_on_error`
    /// must both be 0. Only the store's sessions check it.
    ParameterLogging,
    /// The client could not connect to PostgreSQL.
    Unreachable,
    /// PostgreSQL rejected the authentication.
    AuthenticationFailed,
    /// Another database error.
    Database,
}

impl fmt::Display for RuntimeOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchemaName => f.write_str("the workspace schema name is not valid"),
            Self::UnsupportedServerVersion => f.write_str("PostgreSQL 17 is required"),
            Self::UnsupportedEncoding => f.write_str("the database encoding must be UTF8"),
            Self::SchemaMissing => f.write_str("the workspace schema does not exist"),
            Self::PermissionDenied => {
                f.write_str("the runtime role cannot read the workspace schema")
            }
            Self::LockTimeout => f.write_str("workspace lock wait timed out; retry the open"),
            Self::Older { found } => write!(
                f,
                "the workspace schema is at version {found}, older than {CURRENT_VERSION}; \
                 run the migration"
            ),
            Self::Newer { found } => write!(
                f,
                "the workspace schema is at version {found}, newer than {CURRENT_VERSION}"
            ),
            Self::VersionUnreadable => f.write_str("the workspace schema version is unreadable"),
            Self::SchemaCorrupt => f.write_str("the workspace schema is incomplete or corrupt"),
            Self::StoreIdMismatch => {
                f.write_str("the workspace store_id is not the expected store_id")
            }
            Self::WorkspaceLockMismatch => f.write_str("the fence needs a lock for this schema"),
            Self::ParameterLogging => {
                f.write_str("the server can log bind values; set log_parameter_max_length = 0")
            }
            Self::Unreachable => f.write_str("PostgreSQL server is unreachable"),
            Self::AuthenticationFailed => f.write_str("PostgreSQL authentication failed"),
            Self::Database => f.write_str("database error"),
        }
    }
}

// No `source`: the driver error is dropped on purpose (see the type's doc).
impl std::error::Error for RuntimeOpenError {}

/// Maps a verifier or driver error to its redacted runtime error.
fn redact(error: impl Into<MigrateError>) -> RuntimeOpenError {
    match error.into() {
        MigrateError::UnsupportedServerVersion => RuntimeOpenError::UnsupportedServerVersion,
        MigrateError::UnsupportedEncoding => RuntimeOpenError::UnsupportedEncoding,
        MigrateError::LockTimeout => RuntimeOpenError::LockTimeout,
        MigrateError::Newer { found } => RuntimeOpenError::Newer { found },
        MigrateError::VersionUnreadable => RuntimeOpenError::VersionUnreadable,
        MigrateError::SchemaCorrupt => RuntimeOpenError::SchemaCorrupt,
        MigrateError::Database { sqlstate } => match sqlstate.as_deref() {
            Some("42501") => RuntimeOpenError::PermissionDenied,
            Some("3F000") => RuntimeOpenError::SchemaMissing,
            Some("42P01") => RuntimeOpenError::SchemaCorrupt,
            _ => RuntimeOpenError::Database,
        },
        _ => RuntimeOpenError::Database,
    }
}

/// Redacted setup errors distinguish connection loss from terminal failures.
pub(crate) enum SetupError {
    Connection,
    /// The verifier reports a database error without a SQLSTATE.
    DatabaseWithoutState,
    Terminal(RuntimeOpenError),
}

fn connection_state(code: &str) -> bool {
    code.starts_with("08")
        || [
            SqlState::ADMIN_SHUTDOWN,
            SqlState::CRASH_SHUTDOWN,
            SqlState::CANNOT_CONNECT_NOW,
        ]
        .iter()
        .any(|state| state.code() == code)
}

fn connection_lost(error: &postgres::Error) -> bool {
    error.code().map_or_else(
        || {
            error.is_closed()
                || std::error::Error::source(error)
                    .is_some_and(<dyn std::error::Error>::is::<std::io::Error>)
        },
        |state| connection_state(state.code()),
    )
}

impl SetupError {
    /// Preserves connection loss through session initialization.
    #[cfg(feature = "store")]
    pub(crate) fn initialize(error: postgres::Error) -> Self {
        match Self::from(error) {
            Self::Connection => Self::Connection,
            _ => Self::Terminal(RuntimeOpenError::Database),
        }
    }
}

impl From<postgres::Error> for SetupError {
    fn from(error: postgres::Error) -> Self {
        if connection_lost(&error) {
            Self::Connection
        } else {
            Self::Terminal(redact(error))
        }
    }
}

impl From<MigrateError> for SetupError {
    fn from(error: MigrateError) -> Self {
        match &error {
            MigrateError::Database { sqlstate: None } => Self::DatabaseWithoutState,
            MigrateError::Database {
                sqlstate: Some(code),
            } if connection_state(code) => Self::Connection,
            _ => Self::Terminal(redact(error)),
        }
    }
}

impl From<RuntimeOpenError> for SetupError {
    fn from(error: RuntimeOpenError) -> Self {
        Self::Terminal(error)
    }
}

impl From<SetupError> for RuntimeOpenError {
    fn from(error: SetupError) -> Self {
        match error {
            SetupError::Connection | SetupError::DatabaseWithoutState => Self::Database,
            SetupError::Terminal(error) => error,
        }
    }
}

/// Validates the current workspace schema and reads its stable `store_id`.
///
/// Supply an idle PostgreSQL 17 connection to a UTF8 database as the
/// provisioned runtime role. The notice callback must not log server text.
/// Run this blocking check off Tokio worker threads. It uses a read-only
/// transaction and does not change session settings or run migrations. It
/// locks the workspace tables against exclusive DDL before taking fresh
/// catalog and metadata snapshots, and reads `meta` only from the relation it
/// locked. Each lock wait is bounded at 5 s. It needs read access to those
/// tables. With `expected`, it also refuses a workspace with another
/// `store_id`.
///
/// The verifier detects accidental changes to the workspace. It does not
/// defend against a hostile schema owner or establish writer ownership.
///
/// # Errors
///
/// Returns a redacted [`RuntimeOpenError`] for invalid schema names,
/// unsupported server settings, missing access, lock timeouts, older, newer
/// or incompatible workspaces, a `store_id` mismatch, or database errors.
pub fn open_runtime(
    client: &mut Client,
    schema: &str,
    expected: Option<StoreId>,
) -> Result<StoreId, RuntimeOpenError> {
    if !valid_schema_name(schema) {
        return Err(RuntimeOpenError::InvalidSchemaName);
    }

    let mut transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .read_only(true)
        .start()
        .map_err(redact)?;
    check_server_settings(&mut transaction).map_err(redact)?;
    validate(transaction, schema, expected).map_err(RuntimeOpenError::from)
}

/// The statements that the workspace checks run: on a `postgres`
/// transaction, or on a store session's own.
pub(crate) trait Sql {
    fn batch_execute(&mut self, sql: &str) -> Result<(), postgres::Error>;
    fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, postgres::Error>;
    fn query_one(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, postgres::Error>;
    fn query_opt(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, postgres::Error>;
    fn commit(self) -> Result<(), postgres::Error>
    where
        Self: Sized;
}

impl Sql for Transaction<'_> {
    fn batch_execute(&mut self, sql: &str) -> Result<(), postgres::Error> {
        Transaction::batch_execute(self, sql)
    }
    fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, postgres::Error> {
        Transaction::query(self, sql, params)
    }
    fn query_one(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, postgres::Error> {
        Transaction::query_one(self, sql, params)
    }
    fn query_opt(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, postgres::Error> {
        Transaction::query_opt(self, sql, params)
    }
    fn commit(self) -> Result<(), postgres::Error> {
        Transaction::commit(self)
    }
}

/// Checks the workspace after the server checks in a read-only
/// `READ COMMITTED` transaction. Commits the transaction on success.
pub(crate) fn validate(
    mut transaction: impl Sql,
    schema: &str,
    expected: Option<StoreId>,
) -> Result<StoreId, SetupError> {
    if !valid_schema_name(schema) {
        return Err(RuntimeOpenError::InvalidSchemaName.into());
    }
    transaction.batch_execute("SET LOCAL lock_timeout = '5s'")?;
    set_verifier_settings(&mut transaction)?;
    let meta = format!("\"{schema}\".meta");
    transaction
        .batch_execute(&format!("LOCK TABLE ONLY {meta} IN ACCESS SHARE MODE"))
        .map_err(|error| match error.code() {
            Some(&SqlState::UNDEFINED_TABLE) => RuntimeOpenError::Older { found: 0 }.into(),
            _ => SetupError::from(error),
        })?;
    let (meta_oid, meta_valid) =
        locked_meta(&mut transaction, schema)?.ok_or(RuntimeOpenError::SchemaCorrupt)?;
    if !meta_valid {
        return Err(RuntimeOpenError::SchemaCorrupt.into());
    }
    // Every version has the first migration's tables.
    lock_runtime_tables(&mut transaction, schema, &SCHEMA_FACTS[..1])?;
    let version = match read_version(&mut transaction, &meta, Some(meta_oid)) {
        Err(MigrateError::VersionUnreadable)
            if locked_meta(&mut transaction, schema)?.map(|(oid, _)| oid) != Some(meta_oid) =>
        {
            return Err(RuntimeOpenError::SchemaCorrupt.into());
        }
        version => version?,
    };
    if version > CURRENT_VERSION {
        return Err(RuntimeOpenError::Newer { found: version }.into());
    }
    if version < CURRENT_VERSION {
        return Err(RuntimeOpenError::Older { found: version }.into());
    }
    lock_runtime_tables(&mut transaction, schema, &SCHEMA_FACTS[1..])?;
    let store_id = verify_schema(
        &mut transaction,
        schema,
        &meta,
        &CURRENT_VERSION.to_string(),
        Some(meta_oid),
    )?;
    if expected.is_some_and(|expected| expected != store_id) {
        return Err(RuntimeOpenError::StoreIdMismatch.into());
    }
    transaction.commit()?;
    Ok(store_id)
}

/// The OID of the locked `meta` table in `schema`. The Boolean checks for
/// text `key` and `value` columns and both row security flags off.
fn locked_meta(
    transaction: &mut impl Sql,
    schema: &str,
) -> Result<Option<(u32, bool)>, SetupError> {
    let Some(row) = transaction
        .query_opt(
            "SELECT c.oid, NOT c.relrowsecurity AND NOT c.relforcerowsecurity \
             AND (SELECT pg_catalog.count(*) OPERATOR(pg_catalog.=) 2 \
                 FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid OPERATOR(pg_catalog.=) c.oid AND NOT a.attisdropped \
                   AND a.attname OPERATOR(pg_catalog.=) ANY (ARRAY['key', 'value']::pg_catalog.name[]) \
                   AND a.atttypid OPERATOR(pg_catalog.=) 'pg_catalog.text'::pg_catalog.regtype) \
             FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid OPERATOR(pg_catalog.=) c.relnamespace \
             WHERE n.nspname OPERATOR(pg_catalog.=) $1::pg_catalog.name \
               AND c.relname OPERATOR(pg_catalog.=) 'meta'::pg_catalog.name \
               AND c.relkind OPERATOR(pg_catalog.=) 'r'::pg_catalog.\"char\" \
               AND EXISTS (SELECT 1 FROM pg_catalog.pg_locks l \
                   WHERE l.locktype OPERATOR(pg_catalog.=) 'relation'::pg_catalog.text \
                     AND l.relation OPERATOR(pg_catalog.=) c.oid \
                     AND l.pid OPERATOR(pg_catalog.=) pg_catalog.pg_backend_pid() \
                     AND l.granted)",
            &[&schema],
        )
        ?
    else {
        return Ok(None);
    };
    Ok(Some((row.try_get(0)?, row.try_get(1)?)))
}
