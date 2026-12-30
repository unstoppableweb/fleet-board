//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). It has workspace migrations and runtime schema validation.
//! `boardd` uses it for `boardd migrate` and, with `--store postgres`,
//! for the daemon (internal use only). The first part of the `Store` is
//! [`PgStore`], which builds with the `store` feature. The other
//! methods and the full conformance suite are not in place yet.
//! [`WorkspaceLock`] keeps one boardd on each workspace schema.

#[cfg(feature = "store")]
mod connect;
mod grants;
#[cfg(feature = "store")]
mod lock;
mod migrate;
mod open;
#[cfg(feature = "store")]
mod store;

#[cfg(feature = "store")]
pub use connect::{
    Connect, Connector, ConnectorError, Endpoint, EndpointError, TlsFailure, TlsMode, TlsStream,
    UrlError,
};
pub use grants::{GrantsError, runtime_grants_sql};
#[cfg(feature = "store")]
pub use lock::{FAILSAFE, LockError, WorkspaceLock, WriteFence, lock_key, lock_probe_sql};
pub use migrate::{CURRENT_VERSION, MigrateError, MigrateOutcome, migrate};
pub use open::{RuntimeOpenError, open_runtime};
#[cfg(feature = "store")]
pub use store::PgStore;
#[cfg(feature = "pg-tests")]
#[doc(hidden)]
pub use store::testing as store_tests;

/// Opens the store for the `it` binary's conformance cases.
/// Blocks: call it off Tokio worker threads.
///
/// # Errors
///
/// A redacted [`RuntimeOpenError`], as the store's own open.
#[cfg(feature = "pg-tests")]
#[doc(hidden)]
pub fn conformance_store(
    runtime: &postgres::Config,
    schema: &str,
    expected: Option<board_core::StoreId>,
) -> Result<std::sync::Arc<dyn board_store::Store>, RuntimeOpenError> {
    let store = store::PgStore::open(runtime, postgres::NoTls, schema, expected)?
        .with_conformance_page_budget();
    Ok(std::sync::Arc::new(store))
}
