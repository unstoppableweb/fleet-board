//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). It has workspace migrations and runtime schema validation.
//! `boardd` does not depend on it. The first part of the `Store` (`PgStore`)
//! is staged behind the `unstable-store` feature until every method and the
//! full conformance suite are in place.

mod migrate;
mod open;
#[cfg(feature = "unstable-store")]
mod store;

pub use migrate::{CURRENT_VERSION, MigrateError, migrate};
pub use open::{RuntimeOpenError, open_runtime};
#[cfg(feature = "unstable-store")]
pub use store::PgStore;
