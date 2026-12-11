//! Read-only runtime validation of an already provisioned workspace.

use std::fmt;

use board_core::StoreId;
use postgres::{Client, IsolationLevel};

use crate::migrate::{
    CURRENT_VERSION, MigrateError, check_server_settings, lock_runtime_tables,
    set_verifier_settings, valid_schema_name, verify_schema,
};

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
    /// The workspace schema or its metadata is invalid or unreadable.
    MetadataUnreadable,
}

impl fmt::Display for RuntimeOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchemaName => f.write_str("the workspace schema name is not valid"),
            Self::UnsupportedServerVersion => f.write_str("PostgreSQL 17 is required"),
            Self::UnsupportedEncoding => f.write_str("the database encoding must be UTF8"),
            Self::MetadataUnreadable => {
                f.write_str("the workspace schema or its metadata is invalid or unreadable")
            }
        }
    }
}

impl std::error::Error for RuntimeOpenError {}

/// Validates the current workspace schema and reads its stable `store_id`.
///
/// Supply an idle PostgreSQL 17 connection to a UTF8 database as the
/// provisioned runtime role. The notice callback must not log server text.
/// Run this blocking check off Tokio worker threads. It uses a read-only
/// transaction and does not change session settings or run migrations. It
/// locks the workspace tables against exclusive DDL before taking fresh
/// catalog and metadata snapshots. It needs read access to those tables.
///
/// The verifier detects accidental changes to the workspace. It does not
/// defend against a hostile schema owner or establish writer ownership.
///
/// # Errors
///
/// Returns a redacted error for invalid schema names, unsupported server
/// settings, incompatible workspaces or database errors.
pub fn open_runtime(client: &mut Client, schema: &str) -> Result<StoreId, RuntimeOpenError> {
    if !valid_schema_name(schema) {
        return Err(RuntimeOpenError::InvalidSchemaName);
    }

    let mut transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .read_only(true)
        .start()
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    check_server_settings(&mut transaction).map_err(|error| match error {
        MigrateError::UnsupportedServerVersion => RuntimeOpenError::UnsupportedServerVersion,
        MigrateError::UnsupportedEncoding => RuntimeOpenError::UnsupportedEncoding,
        _ => RuntimeOpenError::MetadataUnreadable,
    })?;
    set_verifier_settings(&mut transaction).map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    lock_runtime_tables(&mut transaction, schema)
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    let store_id = verify_schema(
        &mut transaction,
        schema,
        &format!("\"{schema}\".meta"),
        &CURRENT_VERSION.to_string(),
    )
    .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    transaction
        .commit()
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    Ok(store_id)
}
