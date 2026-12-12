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
