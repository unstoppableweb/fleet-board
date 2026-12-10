//! One disposable workspace per case: a schema, a migrator role that owns
//! it, and a runtime role with data privileges only. The connection input
//! and the error text come from `harness`. No case here runs under the
//! probe deadline, because these cases write.

use std::{
    error::Error,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use postgres::{Client, Config};

use crate::harness::{connect, safe, server_config, sqlstate_text};

/// The checked SQLSTATE text of a failed statement, or `None` when it
/// succeeded.
pub(crate) fn sqlstate<T>(result: Result<T, postgres::Error>) -> Option<String> {
    result.err().map(|error| {
        error.code().map_or_else(
            || "no SQLSTATE".to_owned(),
            |code| sqlstate_text(code.code()),
        )
    })
}

/// One disposable workspace. Drop it after every client of its roles. No
/// `Debug`: it holds the connection settings.
pub(crate) struct Workspace {
    config: Config,
    pub(crate) schema: String,
    migrator: String,
    runtime: String,
}

impl Workspace {
    /// Makes the schema and both roles. The migrator owns the schema. The
    /// runtime role gets `USAGE` on it and data privileges on every table
    /// and sequence that the migrator makes there, and nothing more.
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let config = server_config()?;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let schema = format!("fbt_{}_{nanos}_{next}", std::process::id());
        let workspace = Self {
            migrator: format!("{schema}_mig"),
            runtime: format!("{schema}_rt"),
            schema,
            config,
        };
        let (schema, migrator, runtime) =
            (&workspace.schema, &workspace.migrator, &workspace.runtime);
        let mut admin = workspace.admin()?;
        admin
            .batch_execute(&format!(
                "CREATE ROLE {migrator} LOGIN NOINHERIT NOCREATEDB NOCREATEROLE; \
                 CREATE ROLE {runtime} LOGIN NOINHERIT NOCREATEDB NOCREATEROLE; \
                 CREATE SCHEMA {schema} AUTHORIZATION {migrator}; \
                 GRANT USAGE ON SCHEMA {schema} TO {runtime}; \
                 ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} IN SCHEMA {schema} \
                     GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {runtime}; \
                 ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} IN SCHEMA {schema} \
                     GRANT USAGE, SELECT ON SEQUENCES TO {runtime};"
            ))
            .map_err(safe("make the workspace"))?;
        Ok(workspace)
    }

    /// A connection as the server's administrator user.
    pub(crate) fn admin(&self) -> Result<Client, String> {
        connect(&self.config, "connect as administrator")
    }

    /// A connection as the migrator role, with no search path set.
    pub(crate) fn migrator(&self) -> Result<Client, String> {
        let mut config = self.config.clone();
        config.user(&self.migrator);
        connect(&config, "connect as migrator")
    }

    /// A connection as the runtime role, with no search path set.
    pub(crate) fn runtime(&self) -> Result<Client, String> {
        let mut config = self.config.clone();
        config.user(&self.runtime);
        connect(&config, "connect as runtime")
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        // Best effort: the server is disposable, so a failed cleanup leaves
        // only test objects behind.
        if let Ok(mut admin) = self.admin() {
            let _ = admin.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE; \
                 DROP OWNED BY {migrator}, {runtime}; \
                 DROP ROLE IF EXISTS {migrator}; \
                 DROP ROLE IF EXISTS {runtime};",
                schema = self.schema,
                migrator = self.migrator,
                runtime = self.runtime,
            ));
        }
    }
}
