//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). So far it has workspace migrations and runtime metadata validation.
//! `boardd` does not depend on it.

mod migrate;
mod open;

pub use migrate::{CURRENT_VERSION, MigrateError, migrate};
pub use open::{RuntimeOpenError, open_runtime};
