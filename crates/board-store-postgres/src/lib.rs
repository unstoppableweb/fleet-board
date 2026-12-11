//! The PostgreSQL store backend (ADR 0004, ARCHITECTURE §6 "Postgres
//! later"). So far it has only the schema migrations of a workspace schema.
//! `boardd` does not depend on it.

mod migrate;

pub use migrate::{CURRENT_VERSION, MigrateError, migrate};
