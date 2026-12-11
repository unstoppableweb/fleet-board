//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). It has workspace migrations, runtime schema validation and a
//! first part of the `Store` ([`PgStore`]). `boardd` does not depend on it.

mod migrate;
mod open;
mod store;

pub use migrate::{CURRENT_VERSION, MigrateError, migrate};
pub use open::{RuntimeOpenError, open_runtime};
pub use store::PgStore;
