//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). It has workspace migrations and runtime schema validation.
//! `boardd` does not depend on it. The first part of the `Store` is crate
//! private and builds only with `pg-tests`, until every method and the full
//! conformance suite are in place.

mod migrate;
mod open;
#[cfg(feature = "pg-tests")]
mod store;

pub use migrate::{CURRENT_VERSION, MigrateError, migrate};
pub use open::{RuntimeOpenError, open_runtime};
#[cfg(feature = "pg-tests")]
#[doc(hidden)]
pub use store::testing as store_tests;

/// Opens the crate-private store for the `it` binary's conformance cases.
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
    let store = store::PgStore::open(runtime, postgres::NoTls, schema, expected)?;
    Ok(std::sync::Arc::new(store))
}
