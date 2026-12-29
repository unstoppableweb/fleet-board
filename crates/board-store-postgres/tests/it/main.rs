//! The single integration test binary for `board-store-postgres`
//! (docs/agents/rust.md "Testing"): one module per area. It builds only
//! with the `pg-tests` feature and needs a disposable PostgreSQL server.

mod connect;
mod fixture;
mod grants;
mod harness;
mod lock;
mod schema;
mod store;
