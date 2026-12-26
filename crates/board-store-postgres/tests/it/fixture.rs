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
    migrator_password: String,
    runtime_password: String,
}

impl Workspace {
    /// Makes the schema, its private lock table and both roles. The migrator
    /// owns the schema. The runtime role starts with schema usage and default
    /// sequence privileges only.
    pub(crate) fn new() -> Result<Self, Box<dyn Error>> {
        Self::new_on(server_config()?)
    }

    /// [`Workspace::new`] on the server that `config` names.
    pub(crate) fn new_on(mut config: Config) -> Result<Self, Box<dyn Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut admin = connect(&config, "connect as administrator")?;
        let database: String = admin
            .query_one("SELECT pg_catalog.current_database()::text", &[])
            .map_err(safe("identify the database"))?
            .try_get(0)
            .map_err(safe("read the database name"))?;
        // pg_trgm is per database; serialize concurrent CREATE EXTENSION
        // calls across threads and test binaries with a transaction lock.
        admin
            .batch_execute(
                "BEGIN; \
                 SELECT pg_catalog.pg_advisory_xact_lock(780011); \
                 CREATE EXTENSION IF NOT EXISTS pg_trgm; \
                 COMMIT;",
            )
            .map_err(safe("install pg_trgm"))?;
        config.dbname(&database);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let schema = format!("fbt_{}_{nanos}_{next}", std::process::id());
        let migrator = format!("{schema}_mig");
        let runtime = format!("{schema}_rt");
        let mut setup = admin.transaction().map_err(safe("start workspace setup"))?;
        setup
            .batch_execute(&format!(
                "SET LOCAL log_error_verbosity = 'terse'; \
                 SET LOCAL password_encryption = 'scram-sha-256'; \
                 DO $$ DECLARE \
                     migrator_password text := pg_catalog.gen_random_uuid()::text; \
                     runtime_password text := pg_catalog.gen_random_uuid()::text; \
                 BEGIN \
                     EXECUTE pg_catalog.format(\
                         'CREATE ROLE %I LOGIN NOINHERIT NOCREATEDB NOCREATEROLE PASSWORD %L', \
                         '{migrator}', migrator_password); \
                     EXECUTE pg_catalog.format(\
                         'CREATE ROLE %I LOGIN NOINHERIT NOCREATEDB NOCREATEROLE PASSWORD %L', \
                         '{runtime}', runtime_password); \
                     PERFORM pg_catalog.set_config('board_test.migrator_password', migrator_password, true); \
                     PERFORM pg_catalog.set_config('board_test.runtime_password', runtime_password, true); \
                 END $$; \
                 ALTER ROLE {migrator} SET log_parameter_max_length = 0; \
                 ALTER ROLE {migrator} SET debug_print_plan = off; \
                 ALTER ROLE {runtime} SET log_parameter_max_length = 0; \
                 ALTER ROLE {runtime} SET log_parameter_max_length_on_error = 0; \
                 ALTER ROLE {runtime} SET debug_print_plan = off; \
                 CREATE SCHEMA {schema} AUTHORIZATION {migrator}; \
                 SET LOCAL ROLE {migrator}; \
                 CREATE TABLE {schema}.migration_lock (); RESET ROLE; \
                 GRANT USAGE ON SCHEMA {schema} TO {runtime}; \
                 ALTER DEFAULT PRIVILEGES FOR ROLE {migrator} IN SCHEMA {schema} \
                     GRANT USAGE, SELECT ON SEQUENCES TO {runtime};"
            ))
            .map_err(safe("make the workspace"))?;
        let passwords = setup
            .query_one(
                "SELECT pg_catalog.current_setting('board_test.migrator_password'), \
                        pg_catalog.current_setting('board_test.runtime_password')",
                &[],
            )
            .map_err(safe("get the test passwords"))?;
        let workspace = Self {
            config,
            schema,
            migrator,
            runtime,
            migrator_password: passwords
                .try_get(0)
                .map_err(safe("read the migrator password"))?,
            runtime_password: passwords
                .try_get(1)
                .map_err(safe("read the runtime password"))?,
        };
        setup.commit().map_err(safe("commit workspace setup"))?;
        Ok(workspace)
    }

    /// Grants runtime access to the ported tables after migration. The
    /// runtime role can read `meta` but cannot change it.
    pub(crate) fn grant_runtime_access(&self) -> Result<(), String> {
        self.grant_v3_runtime_access()?;
        self.migrator()?
            .batch_execute(&format!(
                "GRANT SELECT, INSERT, UPDATE, DELETE ON
                     {schema}.attachments, {schema}.blob_erasures, {schema}.comments,
                     {schema}.item_relations, {schema}.item_subscribers, {schema}.items,
                     {schema}.project_milestones TO {runtime};
                 GRANT SELECT, INSERT, UPDATE ON
                     {schema}.blob_states, {schema}.item_waits, {schema}.mention_events, {schema}.mention_sources,
                     {schema}.wiki_pages, {schema}.wiki_vault_usage TO {runtime};
                 GRANT SELECT, INSERT, DELETE ON
                     {schema}.favorites,
                     {schema}.comment_reaction_notices, {schema}.comment_reactions,
                     {schema}.comment_revisions, {schema}.comment_thread_participants,
                     {schema}.item_description_revisions, {schema}.item_fields, {schema}.item_labels,
                     {schema}.item_links, {schema}.item_pull_requests, {schema}.mentions,
                     {schema}.task_deps, {schema}.wiki_revisions TO {runtime};
                 GRANT SELECT, INSERT ON
                     {schema}.blob_erasure_sources, {schema}.event_scope_boards,
                     {schema}.item_aliases, {schema}.item_key_aliases TO {runtime};",
                schema = self.schema,
                runtime = self.runtime,
            ))
            .map_err(safe("grant version 5 runtime access"))
    }

    /// Grants the runtime access needed by tests that start at version 3 or 4.
    pub(crate) fn grant_v3_runtime_access(&self) -> Result<(), String> {
        self.migrator()?
            .batch_execute(&format!(
                "GRANT SELECT ON {schema}.agents, {schema}.board_aliases, {schema}.board_members, \
                     {schema}.board_watches, {schema}.boards, {schema}.deliveries, \
                     {schema}.delivery_channels, {schema}.events, {schema}.hook_cursors, \
                     {schema}.idempotency, {schema}.inbox_events, {schema}.inbox_overflow_items, \
                     {schema}.inbox_overflow_topics, {schema}.instruction_revisions, {schema}.labels, \
                     {schema}.messages, {schema}.meta, {schema}.settings, {schema}.statuses TO {runtime}; \
                 GRANT INSERT, UPDATE, DELETE ON {schema}.agents, \
                     {schema}.events, {schema}.messages, {schema}.inbox_events, \
                     {schema}.boards, {schema}.board_aliases TO {runtime};",
                schema = self.schema,
                runtime = self.runtime,
            ))
            .map_err(safe("grant runtime access"))
    }

    /// Grants the runtime role the table writes that `PgStore` makes.
    pub(crate) fn grant_store_access(&self) -> Result<(), String> {
        self.grant_runtime_access()?;
        self.migrator()?
            .batch_execute(&format!(
                "REVOKE INSERT, UPDATE, DELETE ON {schema}.agents, {schema}.events, \
                     {schema}.messages, {schema}.inbox_events, {schema}.boards, \
                     {schema}.board_aliases FROM {runtime}; \
                 GRANT INSERT ON {schema}.events, {schema}.inbox_events, \
                     {schema}.instruction_revisions TO {runtime}; \
                 GRANT UPDATE (data, redacted) ON {schema}.events TO {runtime}; \
                 GRANT UPDATE (result) ON {schema}.idempotency TO {runtime}; \
                 GRANT UPDATE (data) ON {schema}.inbox_events TO {runtime}; \
                 GRANT UPDATE (state, created_at, next_at, batch_key, batch_data, attempt, \
                     started_at, finished_at, failing_ms, interval_at, waits, lane) \
                     ON {schema}.deliveries TO {runtime}; \
                 GRANT DELETE ON {schema}.boards, {schema}.instruction_revisions TO {runtime}; \
                 GRANT INSERT, UPDATE ON {schema}.agents, {schema}.boards, {schema}.settings, \
                     {schema}.messages, {schema}.hook_cursors, {schema}.inbox_overflow_topics, \
                     {schema}.inbox_overflow_items TO {runtime}; \
                 GRANT DELETE ON {schema}.messages, {schema}.inbox_events, \
                     {schema}.inbox_overflow_topics, \
                     {schema}.inbox_overflow_items TO {runtime}; \
                 GRANT INSERT, DELETE ON {schema}.board_aliases, {schema}.idempotency TO {runtime}; \
                 GRANT INSERT, UPDATE, DELETE ON {schema}.board_members, {schema}.statuses, \
                     {schema}.board_watches, {schema}.labels TO {runtime}; \
                 GRANT INSERT, UPDATE, DELETE ON {schema}.delivery_channels TO {runtime}; \
                 GRANT INSERT, DELETE ON {schema}.deliveries TO {runtime};",
                schema = self.schema,
                runtime = self.runtime,
            ))
            .map_err(safe("grant store access"))
    }

    /// The server administrator's connection settings.
    pub(crate) fn admin_config(&self) -> Config {
        self.config.clone()
    }

    /// A connection as the server's administrator user.
    pub(crate) fn admin(&self) -> Result<Client, String> {
        connect(&self.config, "connect as administrator")
    }

    /// A connection as the migrator role, with no search path set.
    pub(crate) fn migrator(&self) -> Result<Client, String> {
        connect(&self.migrator_config(), "connect as migrator")
    }

    /// A configuration for a dedicated migration connection.
    pub(crate) fn migrator_config(&self) -> Config {
        let mut config = self.config.clone();
        config
            .user(&self.migrator)
            .password(&self.migrator_password);
        config
    }

    /// A connection as the runtime role, with no search path set.
    pub(crate) fn runtime(&self) -> Result<Client, String> {
        connect(&self.runtime_config(), "connect as runtime")
    }

    /// A configuration for checking migration refusal as the runtime role.
    pub(crate) fn runtime_config(&self) -> Config {
        let mut config = self.config.clone();
        config.user(&self.runtime).password(&self.runtime_password);
        config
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
