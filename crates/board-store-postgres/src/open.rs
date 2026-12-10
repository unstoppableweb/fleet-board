//! Read-only runtime validation of an already provisioned workspace.

use std::fmt;

use board_core::StoreId;
use postgres::Client;

use crate::migrate::{CURRENT_VERSION, VERSION_KEY, valid_schema_name};

/// Why a runtime session could not read a current workspace's identity.
///
/// Never contains a driver error, server message or connection setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeOpenError {
    /// The explicit workspace name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// The workspace is not at [`CURRENT_VERSION`].
    VersionMismatch,
    /// Workspace metadata is missing, inaccessible or invalid.
    MetadataUnreadable,
}

impl fmt::Display for RuntimeOpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSchemaName => f.write_str("the workspace schema name is not valid"),
            Self::VersionMismatch => write!(
                f,
                "the workspace schema must be at PostgreSQL version {CURRENT_VERSION}"
            ),
            Self::MetadataUnreadable => f.write_str("the workspace metadata is unreadable"),
        }
    }
}

impl std::error::Error for RuntimeOpenError {}

/// Reads the stable `store_id` of `schema` from an already connected runtime
/// session. Does not change `search_path`, initialize metadata or run migrations.
///
/// Run this blocking check off Tokio worker threads. The caller supplies a
/// client connected as the workspace's provisioned runtime role, with a notice
/// callback that does not log server text. This only validates metadata; it
/// does not start a store or establish writer ownership.
///
/// # Errors
///
/// Returns a redacted error for an invalid schema name, a version mismatch or
/// unreadable metadata (including database errors).
pub fn open_runtime(client: &mut Client, schema: &str) -> Result<StoreId, RuntimeOpenError> {
    if !valid_schema_name(schema) {
        return Err(RuntimeOpenError::InvalidSchemaName);
    }

    let row = client
        .query_one(
            &format!(
                "SELECT \
                    (SELECT value FROM ONLY \"{schema}\".meta WHERE key OPERATOR(pg_catalog.=) $1), \
                    (SELECT value FROM ONLY \"{schema}\".meta WHERE key OPERATOR(pg_catalog.=) $2) \
                 FROM pg_catalog.pg_class AS relation \
                 JOIN pg_catalog.pg_namespace AS namespace \
                   ON relation.relnamespace OPERATOR(pg_catalog.=) namespace.oid \
                 WHERE namespace.nspname OPERATOR(pg_catalog.=) $3 \
                   AND relation.relname OPERATOR(pg_catalog.=) 'meta' \
                   AND relation.relkind OPERATOR(pg_catalog.=) 'r' \
                   AND relation.relpersistence OPERATOR(pg_catalog.=) 'p'"
            ),
            &[&VERSION_KEY, &"store_id", &schema],
        )
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    let version = row
        .try_get(0)
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    let store_id = row
        .try_get(1)
        .map_err(|_| RuntimeOpenError::MetadataUnreadable)?;
    checked_metadata(version, store_id)
}

fn checked_metadata(
    version: Option<&str>,
    store_id: Option<&str>,
) -> Result<StoreId, RuntimeOpenError> {
    let version = version
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or(RuntimeOpenError::MetadataUnreadable)?;
    if version != CURRENT_VERSION {
        return Err(RuntimeOpenError::VersionMismatch);
    }
    store_id
        .and_then(|value| value.parse().ok())
        .ok_or(RuntimeOpenError::MetadataUnreadable)
}
