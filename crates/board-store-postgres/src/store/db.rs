//! Statement helpers, the write transaction, idempotent replay and the event
//! log. The SQLite store's `db` module is the behavior this one follows.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Instant,
};

use crate::lock::WriteFence;

use board_core::{
    ActorRef, AgentId, Board, BoardId, ConflictReason, Cursor, Event, EventBody, EventKind,
    EventTag, ItemId, Seq, Settings, StoreId, TaskId, Timestamp,
};
use board_store::{
    StoreError, WriteCtx,
    write_scope::{self, Scope},
};
use postgres::{
    IsolationLevel, Row,
    error::{DbError, Severity, SqlState},
    types::{FromSql, ToSql},
};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    CANCELED, JobError, Outcome, RETRY, Recovery, Result,
    client::{PgClient, Tx},
    hosted,
};
use crate::open::{Hidden, Sql};

/// The `settings` key of the row that serializes writers.
pub(crate) const WRITE_LOCK: &str = "postgres_write_lock";

/// Text of [`StoreError::SchemaMismatch`] from a write that sees a
/// schema version other than [`crate::migrate::CURRENT_VERSION`].
pub(crate) const VERSION_MISMATCH: &str =
    "the workspace schema version changed; reconnect with matching binaries";

pub(crate) type Params<'p> = &'p [&'p (dyn ToSql + Sync)];

/// Maps a driver error to a store error with no server text: a message or
/// detail can hold row values.
#[expect(
    clippy::needless_pass_by_value,
    reason = "Owned error adapter is passed directly to map_err."
)]
pub(crate) fn error(error: postgres::Error) -> StoreError {
    let Some(code) = error.code().map(SqlState::code) else {
        let io = std::error::Error::source(&error)
            .is_some_and(<dyn std::error::Error>::is::<std::io::Error>);
        return if error.is_closed() || io {
            StoreError::Unavailable("PostgreSQL connection closed".into())
        } else {
            StoreError::Internal("PostgreSQL client error".into())
        };
    };
    let code = if code.len() == 5 && code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        code
    } else {
        "?????"
    };
    match code {
        "40001" | "40P01" => StoreError::Unavailable(RETRY.into()),
        // A budgeted read turns this into `QueryBudget` (`PgStore::lease`).
        "57014" => StoreError::Unavailable(CANCELED.into()),
        "55P03" | "53300" => StoreError::Unavailable(format!("PostgreSQL busy (SQLSTATE {code})")),
        _ if code.starts_with("08") || code.starts_with("57") => {
            StoreError::Unavailable(format!("PostgreSQL unavailable (SQLSTATE {code})"))
        }
        _ => StoreError::Internal(format!("PostgreSQL error (SQLSTATE {code})")),
    }
}

/// The constraint a unique violation names.
pub(crate) fn unique_violation(error: &postgres::Error) -> Option<&str> {
    error
        .as_db_error()
        .filter(|db| db.code() == &SqlState::UNIQUE_VIOLATION)
        .map(|db| db.constraint().unwrap_or_default())
}

/// Whether the board slug guard refused the write (`slug_reserved`).
pub(crate) fn slug_guard(error: &postgres::Error) -> bool {
    error.code().map(SqlState::code) == Some("FB001")
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Owned error adapter is passed directly to map_err."
)]
/// Fixed text with the error class only: a serde message can quote the
/// stored value (agent names, instructions, replayed results).
pub(crate) fn json_error(error: serde_json::Error) -> StoreError {
    StoreError::Internal(format!(
        "stored data is not valid JSON ({:?})",
        error.classify()
    ))
}
pub(crate) fn invalid(error: impl std::fmt::Display) -> StoreError {
    StoreError::Invalid(error.to_string())
}
/// A method or a case that this backend does not serve.
pub(crate) fn deferred(what: &'static str) -> StoreError {
    StoreError::Unsupported(what)
}
pub(crate) fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(invalid)
}
pub(crate) fn unsigned(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|e| StoreError::Internal(e.to_string()))
}
pub(crate) fn encode(value: &impl Serialize) -> Result<String> {
    let mut projection = serde_json::to_value(value).map_err(json_error)?;
    board_core::strip_agent_presence(&mut projection);
    serde_json::to_string(&projection).map_err(json_error)
}
pub(crate) fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(json_error)
}
pub(crate) fn enum_text(value: &impl Serialize) -> Result<String> {
    serde_json::to_value(value)
        .map_err(json_error)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Internal("expected a leaf enum".into()))
}
pub(crate) fn col<'r, T: FromSql<'r>>(row: &'r Row, index: usize) -> Result<T> {
    row.try_get(index).map_err(error)
}
/// A nullable id column, parsed.
pub(super) fn parsed<T: std::str::FromStr<Err: std::fmt::Display>>(
    row: &Row,
    index: usize,
) -> Result<Option<T>> {
    col::<Option<&str>>(row, index)?
        .map(|value| value.parse().map_err(invalid))
        .transpose()
}

/// The most statements, and the most bytes of statement text, that a
/// capture keeps.
const CAPTURE_STATEMENTS: usize = 256;
const CAPTURE_BYTES: usize = 256 * 1024;

#[derive(Debug, Default)]
struct Kept {
    /// Only statements with this text are kept and counted.
    filter: String,
    sql: Vec<String>,
    bytes: usize,
    overflowed: bool,
}

/// The statements that one test store runs while a [`Recording`] is open.
/// Bind values are not kept. A store with no capture takes no lock.
#[derive(Debug, Default)]
#[cfg_attr(
    not(feature = "pg-tests"),
    allow(unreachable_pub, reason = "the test store exports it")
)]
pub struct Capture(Mutex<Option<Kept>>);

impl Capture {
    fn kept(&self) -> std::sync::MutexGuard<'_, Option<Kept>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, sql: &str) {
        let mut kept = self.kept();
        let Some(kept) = kept.as_mut().filter(|kept| sql.contains(&kept.filter)) else {
            return;
        };
        if kept.sql.len() >= CAPTURE_STATEMENTS || kept.bytes + sql.len() > CAPTURE_BYTES {
            kept.overflowed = true;
        } else {
            kept.bytes += sql.len();
            kept.sql.push(sql.to_owned());
        }
    }
}

#[cfg(feature = "pg-tests")]
impl Capture {
    /// Whether a capture is open.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.kept().is_some()
    }

    /// Starts to keep the statements that hold `filter` (all of them, for
    /// the empty text), from none. The guard stops and clears the capture
    /// when it drops.
    #[must_use]
    pub fn start(self: &Arc<Self>, filter: &str) -> Recording {
        *self.kept() = Some(Kept {
            filter: filter.to_owned(),
            ..Kept::default()
        });
        Recording(Arc::clone(self))
    }
}

/// An open capture of one store.
#[cfg(feature = "pg-tests")]
#[derive(Debug)]
pub struct Recording(Arc<Capture>);

#[cfg(feature = "pg-tests")]
impl Recording {
    /// The statements that ran, each with its schema name. The capture stops.
    ///
    /// # Errors
    ///
    /// The capture overflowed: more than 256 statements or 256 KiB of text.
    pub fn take(self) -> Result<Vec<String>> {
        let kept = self.0.kept().take().unwrap_or_default();
        if kept.overflowed {
            return Err(StoreError::Internal(format!(
                "the statement capture overflowed ({CAPTURE_STATEMENTS} statements or {CAPTURE_BYTES} bytes)"
            )));
        }
        Ok(kept.sql)
    }
}

#[cfg(feature = "pg-tests")]
impl Drop for Recording {
    fn drop(&mut self) {
        self.0.kept().take();
    }
}

/// A transaction bound to one workspace schema. Statements write each table
/// as `@.name`, which becomes `"schema".name`.
pub(crate) struct Conn<'a, 'c> {
    tx: &'a mut Tx<'c>,
    schema: &'a str,
    test_clock: Option<&'a AtomicI64>,
    capture: Option<&'a Capture>,
}

impl<'a, 'c> Conn<'a, 'c> {
    pub(crate) fn new(tx: &'a mut Tx<'c>, schema: &'a str) -> Self {
        Self {
            tx,
            schema,
            test_clock: None,
            capture: None,
        }
    }

    pub(super) fn with_test_clock(mut self, clock: &'a AtomicI64) -> Self {
        self.test_clock = Some(clock);
        self
    }

    pub(super) fn with_capture(mut self, capture: Option<&'a Capture>) -> Self {
        self.capture = capture;
        self
    }

    fn sql(&self, sql: &str) -> String {
        // The schema name is a checked plain identifier (`open_runtime`).
        sql.replace("@.", &format!("\"{}\".", self.schema))
    }
    /// Runs one driver call. The driver logs bind values at debug level, so
    /// each one goes in behind [`Hidden`].
    fn call<R>(
        &mut self,
        sql: &str,
        params: Params<'_>,
        run: impl FnOnce(&mut Tx<'c>, &str, Params<'_>) -> std::result::Result<R, postgres::Error>,
    ) -> std::result::Result<R, postgres::Error> {
        let sql = self.sql(sql);
        if let Some(capture) = self.capture {
            capture.push(&sql);
        }
        let hidden: Vec<Hidden<'_>> = params.iter().map(|param| Hidden(*param)).collect();
        let params: Vec<&(dyn ToSql + Sync)> = hidden.iter().map(|param| param as _).collect();
        run(&mut *self.tx, &sql, &params)
    }
    pub(crate) fn rows(&mut self, sql: &str, params: Params<'_>) -> Result<Vec<Row>> {
        self.call(sql, params, |tx, sql, p| tx.query(sql, p))
            .map_err(error)
    }
    pub(crate) fn opt(&mut self, sql: &str, params: Params<'_>) -> Result<Option<Row>> {
        self.call(sql, params, |tx, sql, p| tx.query_opt(sql, p))
            .map_err(error)
    }
    pub(crate) fn row(&mut self, sql: &str, params: Params<'_>) -> Result<Row> {
        self.call(sql, params, |tx, sql, p| tx.query_one(sql, p))
            .map_err(error)
    }
    pub(crate) fn exec(&mut self, sql: &str, params: Params<'_>) -> Result<u64> {
        self.call(sql, params, |tx, sql, p| tx.execute(sql, p))
            .map_err(error)
    }
    pub(crate) fn set_statement_timeout(&mut self, millis: u128) -> Result<()> {
        let sql = format!("SET LOCAL statement_timeout = {millis}");
        self.call(&sql, &[], |tx, sql, _| tx.batch_execute(sql))
            .map_err(error)
    }
    /// One statement in a savepoint: a refused statement leaves the
    /// transaction usable, so the caller can read why it was refused.
    pub(crate) fn guarded(
        &mut self,
        sql: &str,
        params: Params<'_>,
    ) -> Result<std::result::Result<u64, postgres::Error>> {
        let mut savepoint = self.tx.savepoint("guarded").map_err(error)?;
        let result = Conn::new(&mut savepoint, self.schema)
            .with_capture(self.capture)
            .call(sql, params, |tx, sql, p| tx.execute(sql, p));
        match result {
            Ok(count) => savepoint.commit().map(|()| Ok(count)).map_err(error),
            Err(refused) => savepoint.rollback().map(|()| Err(refused)).map_err(error),
        }
    }
    /// One query in a savepoint: a refused statement rolls back to the
    /// savepoint and leaves the enclosing transaction usable; savepoint
    /// setup, commit, or rollback failures propagate as store errors.
    pub(super) fn guarded_rows(
        &mut self,
        sql: &str,
        params: Params<'_>,
        redaction: &super::watches::RedactionState,
    ) -> Result<std::result::Result<Vec<Row>, postgres::Error>> {
        let mut savepoint = self.tx.savepoint("guarded").map_err(error)?;
        #[cfg(not(feature = "pg-tests"))]
        let _ = redaction;
        #[cfg(feature = "pg-tests")]
        let (sql, params) = if redaction.take_probe(super::watches::PROBE_WATCH_READER_ROLLBACK) {
            // Remove the savepoint so PostgreSQL rejects the rollback.
            savepoint
                .batch_execute("RELEASE SAVEPOINT guarded")
                .map_err(error)?;
            ("SELECT 1 / 0", &[] as Params<'_>)
        } else if redaction.take_probe(super::watches::PROBE_FAIL_READERS) {
            ("SELECT 1 / 0", &[] as Params<'_>)
        } else {
            (sql, params)
        };
        let result = Conn::new(&mut savepoint, self.schema)
            .with_capture(self.capture)
            .call(sql, params, |tx, sql, p| tx.query(sql, p));
        match result {
            Ok(rows) => savepoint.commit().map(|()| Ok(rows)).map_err(error),
            Err(refused) => savepoint.rollback().map(|()| Err(refused)).map_err(error),
        }
    }
    pub(crate) fn flag(&mut self, sql: &str, params: Params<'_>) -> Result<bool> {
        col(&self.row(sql, params)?, 0)
    }
    /// The decoded `data` of the first column of each row.
    pub(crate) fn datas<T: DeserializeOwned>(
        &mut self,
        sql: &str,
        params: Params<'_>,
    ) -> Result<Vec<T>> {
        self.rows(sql, params)?
            .iter()
            .map(|row| decode(col::<&str>(row, 0)?))
            .collect()
    }
    /// The decoded `data` of the row of `table` with `id`.
    pub(crate) fn data<T: DeserializeOwned>(
        &mut self,
        table: &str,
        id: impl ToString + Copy,
        what: &'static str,
    ) -> Result<T> {
        let sql = if table == "items" {
            format!(
                "SELECT {} FROM @.items i WHERE i.id=$1",
                item_json("i", "data")
            )
        } else {
            format!("SELECT data FROM @.{table} WHERE id=$1")
        };
        let row = self.opt(&sql, &[&id.to_string()])?;
        decode(col(&row.ok_or(StoreError::NotFound { what })?, 0)?)
    }
}

/// SQL expression for an `items` JSON column (`card` or `data`) with
/// `{"id","name"}` added as top-level `milestone` when `milestone_id` is set.
pub(crate) fn item_json(alias: &str, column: &str) -> String {
    format!(
        "CASE WHEN {alias}.milestone_id IS NULL THEN {alias}.{column} \
         ELSE ({alias}.{column}::jsonb || COALESCE(\
         (SELECT jsonb_build_object('milestone',jsonb_build_object('id',pm.id,'name',pm.name)) \
         FROM @.project_milestones pm WHERE pm.id={alias}.milestone_id),'{{}}'::jsonb))::text END"
    )
}

pub(crate) fn head(c: &mut Conn<'_, '_>, store_id: StoreId) -> Result<Cursor> {
    let row = c.opt(
        "SELECT seq,tag FROM @.events ORDER BY seq DESC LIMIT 1",
        &[],
    )?;
    row.map_or(Ok(Cursor::start(store_id)), |row| {
        Ok(Cursor {
            store_id,
            seq: Seq(unsigned(col(&row, 0)?)?),
            tag: EventTag(u32::try_from(col::<i64>(&row, 1)?).map_err(invalid)?),
        })
    })
}

/// The workspace still has this store's identity, read in the caller's
/// transaction: a reset or a replaced workspace is never served.
pub(crate) fn same_workspace(c: &mut Conn<'_, '_>, store_id: StoreId) -> Result<()> {
    let row = c.opt("SELECT value FROM @.meta WHERE key='store_id'", &[])?;
    match row.map(|row| col::<String>(&row, 0)).transpose()? {
        Some(id) if id == store_id.to_string() => Ok(()),
        _ => Err(StoreError::Unavailable(
            "the workspace has another store_id".into(),
        )),
    }
}

/// Release the shared lock before the reader takes its own snapshot.
pub(super) fn settle_writes(
    client: &mut PgClient,
    schema: &str,
    store_id: StoreId,
    deadline: Instant,
) -> Result<()> {
    let mut tx = client
        .transaction(IsolationLevel::ReadCommitted, false)
        .map_err(error)?;
    let left = deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| StoreError::Unavailable(CANCELED.into()))?;
    let millis = left.as_millis().clamp(1, super::MAX_STATEMENT_MS);
    tx.batch_execute(&format!("SET LOCAL statement_timeout = {millis}"))
        .map_err(error)?;
    let mut conn = Conn::new(&mut tx, schema);
    let lock = format!("SELECT 1 FROM @.settings WHERE key='{WRITE_LOCK}' FOR SHARE");
    conn.opt(&lock, &[])?
        .ok_or_else(|| StoreError::Internal("write lock row missing".into()))?;
    check_meta(&mut conn, store_id)?;
    tx.commit().map_err(error)
}

/// One SQL statement for workspace identity and schema version, used
/// under the write lock. `store_id` is checked before schema version so
/// the error priority is deterministic regardless of SQL row order.
pub(crate) fn check_meta(c: &mut Conn<'_, '_>, store_id: StoreId) -> Result<()> {
    let rows = c.rows(
        "SELECT key, value FROM @.meta \
         WHERE key IN ('store_id', 'postgres_schema')",
        &[],
    )?;
    let mut id_ok = false;
    let mut ver_ok = false;
    for row in &rows {
        match col::<String>(row, 0)?.as_str() {
            "store_id" => {
                let id: String = col(row, 1)?;
                id_ok = id == store_id.to_string();
            }
            "postgres_schema" => {
                let v: String = col(row, 1)?;
                ver_ok = v == crate::migrate::CURRENT_VERSION.to_string();
            }
            _ => {}
        }
    }
    if !id_ok {
        return Err(StoreError::Unavailable(
            "the workspace has another store_id".into(),
        ));
    }
    if !ver_ok {
        return Err(StoreError::SchemaMismatch(VERSION_MISMATCH.into()));
    }
    Ok(())
}

pub(crate) fn check_cursor(c: &mut Conn<'_, '_>, store_id: StoreId, cursor: &Cursor) -> Result<()> {
    if cursor.store_id != store_id {
        return Err(StoreError::SnapshotRequired);
    }
    if cursor.seq == Seq::ZERO {
        return Ok(());
    }
    let seq = i64::try_from(cursor.seq.0).map_err(|_| StoreError::SnapshotRequired)?;
    let tag = c.opt("SELECT tag FROM @.events WHERE seq=$1", &[&seq])?;
    match tag.map(|row| col::<i64>(&row, 0)).transpose()? {
        Some(tag) if tag == i64::from(cursor.tag.0) => Ok(()),
        _ => Err(StoreError::SnapshotRequired),
    }
}

pub(crate) fn settings(c: &mut Conn<'_, '_>) -> Result<Settings> {
    c.opt("SELECT value FROM @.settings WHERE key='inbox'", &[])?
        .map_or_else(|| Ok(Settings::default()), |row| decode(col(&row, 0)?))
}

/// Verifies the workspace lock row in `pg_catalog.pg_locks` on the
/// write's own transaction connection. A missing row, a failed query
/// and an unreadable result each trip the fence and return `FENCED`.
/// That text is not `RETRY`: no retry runs the write again. A fence
/// with no identity is a no-op.
fn check_workspace_lock(tx: &mut super::client::Tx<'_>, fence: &WriteFence) -> Result<()> {
    let Some(id) = fence.identity() else {
        return Ok(());
    };
    #[cfg(feature = "pg-tests")]
    let fault = fence.take_probe_failure();
    #[cfg(not(feature = "pg-tests"))]
    let fault = false;
    let result = if fault {
        tx.query_one("SELECT 1/0", &[])
    } else {
        tx.query_one(
            "SELECT EXISTS(SELECT 1 FROM pg_catalog.pg_locks \
             WHERE locktype OPERATOR(pg_catalog.=) 'advisory' \
             AND granted \
             AND objsubid OPERATOR(pg_catalog.=) 1 \
             AND pid OPERATOR(pg_catalog.=) $1 \
             AND EXISTS (SELECT 1 FROM pg_catalog.pg_stat_get_activity($1) a \
                         WHERE a.backend_start OPERATOR(pg_catalog.=) $3) \
             AND database OPERATOR(pg_catalog.=) \
                 (SELECT oid FROM pg_catalog.pg_database \
                  WHERE datname OPERATOR(pg_catalog.=) \
                      pg_catalog.current_database()) \
             AND ((classid::pg_catalog.int8 \
                       OPERATOR(pg_catalog.<<) 32) \
                  OPERATOR(pg_catalog.|) objid::pg_catalog.int8) \
                 OPERATOR(pg_catalog.=) $2)",
            &[&id.pid, &id.key, &id.backend_start],
        )
    };
    let held = result.ok().and_then(|row| row.try_get::<_, bool>(0).ok());
    if held != Some(true) {
        fence.trip_from_writer();
        return Err(StoreError::Unavailable(super::FENCED.into()));
    }
    Ok(())
}

/// One write transaction (see `PgStore::write`).
pub(super) fn write_once<T: Serialize>(
    client: &mut PgClient,
    (schema, store_id, capture): (&str, StoreId, Option<&Capture>),
    (ctx, admin_grants_only, scope): (&WriteCtx, bool, Option<&Scope>),
    (fence, last_pruned, read_watches, redaction, recovery): (
        &WriteFence,
        &AtomicI64,
        &tokio::sync::Mutex<super::watches::ReadWatches>,
        &super::watches::RedactionState,
        &Recovery,
    ),
    test_clock: impl FnOnce() -> Option<Timestamp>,
    wiki_gate: Option<(BoardId, &str)>,
    f: impl FnOnce(&mut Mutation<'_, '_>) -> Result<T>,
) -> Result<Outcome, JobError> {
    let mut tx = client
        .transaction(IsolationLevel::ReadCommitted, false)
        .map_err(error)?;
    let mut c = Conn::new(&mut tx, schema).with_capture(capture);
    c.tx.batch_execute("SET LOCAL lock_timeout = '5s'")
        .map_err(error)?;
    // One writer per workspace at a time, across processes: `events.seq` is
    // the next number, so the log order is the commit order. A row lock on
    // the workspace's own `settings` row conflicts with no table lock, so
    // VACUUM and ANALYZE never wait for it. Migration 0005 creates the row,
    // so a workspace without it is refused.
    let lock = format!("SELECT 1 FROM @.settings WHERE key='{WRITE_LOCK}' FOR UPDATE");
    c.opt(&lock, &[])?
        .ok_or_else(|| StoreError::Internal("write lock row missing".into()))?;
    check_meta(&mut c, store_id)?;
    let clock = test_clock().unwrap_or_else(Timestamp::now);
    let now_at_write = authorize_at(&mut c, ctx, clock)?;
    let hosted = match &ctx.actor {
        ActorRef::Agent { agent, .. } if admin_grants_only => {
            let scope = scope.ok_or_else(write_scope::missing_scope)?;
            scope.check_agent(agent.id)?;
            Some((agent.id, scope))
        }
        _ => None,
    };
    if let Some((board, method)) = wiki_gate {
        if let Some((member, scope)) = hosted {
            hosted::authorize(&mut c, member, scope)?;
        }
        super::ops::wiki::authorize_write_gate(&mut c, ctx, board, method).map_err(|err| {
            match hosted {
                Some((member, _)) => hosted::error(&mut c, member, err),
                None => err,
            }
        })?;
    }
    let replayed = match hosted {
        Some((member, scope)) => {
            hosted::replay(&mut c, member, ctx, scope)?.map(|stored| Outcome {
                erasure: stored.erasure,
                value: stored.value,
                events: Vec::new(),
                inbox_events: Vec::new(),
                cursor: stored.cursor,
                inbox_cursor: stored.inbox_cursor,
                replayed: true,
                checkpoint: false,
                generation: 0,
            })
        }
        None => replay(&mut c, ctx)?,
    };
    let mut pruned_at: Option<i64> = None;
    let mut redacting = false;
    let mut revocations = Vec::new();
    let mut outcome = if let Some(outcome) = replayed {
        outcome
    } else {
        let proof = hosted
            .map(|(member, scope)| hosted::authorize(&mut c, member, scope))
            .transpose()?;
        let mut m = Mutation {
            c,
            ctx,
            now_at_write,
            events: Vec::new(),
            inbox_events: Vec::new(),
            admin_grants_only,
            checked_boards: Vec::new(),
            checked_ends: Vec::new(),
            mention_notices: Vec::new(),
            blocker_boards: BTreeMap::new(),
            notices: Vec::new(),
            checkpoint: false,
            revoked_agents: Vec::new(),
            deleted_board_grants: Vec::new(),
        };
        let value = f(&mut m).map_err(|error| match hosted {
            Some((member, _)) => hosted::error(&mut m.c, member, error),
            None => error,
        });
        let mut value = serde_json::to_value(value?).map_err(json_error)?;
        board_core::strip_agent_presence(&mut value);
        let ts = ctx.now.0;
        let lp = last_pruned.load(Ordering::Relaxed);
        if ts < lp || ts.saturating_sub(lp) >= 3_600_000 {
            super::inbox::prune(&mut m)?;
            pruned_at = Some(ts);
        }
        let cursor = head(&mut m.c, store_id)?;
        let inbox_cursor = m
            .inbox_events
            .iter()
            .rfind(|event| Some(event.recipient) == ctx.actor.id())
            .map(|event| Cursor {
                store_id,
                seq: event.seq,
                tag: event.tag,
            });
        // Retention uses the caller's time. The replay lookups ignore an
        // expired row. This delete frees its key for the insert below.
        m.c.exec(
            "DELETE FROM @.idempotency WHERE created_at<$1",
            &[&ctx
                .now
                .0
                .saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)],
        )?;
        if let Some(idem) = &ctx.idempotency {
            let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
            let stored = match proof {
                Some(proof) => {
                    let checked = (m.checked_boards, m.checked_ends);
                    hosted::remember(proof, checked, (&idem.method, value.clone()))?
                }
                None => hosted::remember_plain(&value)?,
            };
            #[rustfmt::skip]
            let params: Params<'_> = &[
                &agent.to_string(), &idem.key.as_str(), &idem.method,
                &idem.fingerprint.to_string(), &stored, &cursor.to_string(), &ctx.now.0,
                &inbox_cursor.map(|private| private.to_string()),
            ];
            m.c.exec(
                "INSERT INTO @.idempotency(agent,key,method,fingerprint,result,cursor,created_at,\
                 inbox_cursor) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
                params,
            )?;
        }
        if let Some((member, _)) = hosted {
            hosted::project(&mut m.c, member, &mut value, false)?;
        }
        redacting = m.checkpoint;
        revocations = super::watches::ReadRevocation::collect(
            &m.events,
            &m.revoked_agents,
            &m.deleted_board_grants,
        );
        Outcome {
            erasure: None,
            value,
            events: m.events,
            inbox_events: m.inbox_events,
            cursor,
            inbox_cursor,
            replayed: false,
            checkpoint: m.checkpoint,
            generation: 0,
        }
    };
    let mut readers_read = false;
    let mut peer_changes = revocations
        .iter()
        .any(|(_, change)| matches!(change, super::watches::ReadRevocation::Grant(..)));
    let mut peers = Vec::new();
    let watch_fence = loop {
        if revocations.is_empty() {
            break None;
        }
        let watches = read_watches.blocking_lock();
        if peer_changes && watches.reads_peers() {
            drop(watches);
            peers = super::watches::ReadRevocation::peer_boards(&revocations);
            let mut c = Conn::new(&mut tx, schema).with_capture(capture);
            super::watches::ReadRevocation::read_readers(&mut peers, &mut c, redaction)?;
            peer_changes = false;
            continue;
        }
        if readers_read || !watches.reads_item_moves() {
            break Some(watches);
        }
        drop(watches);
        let mut c = Conn::new(&mut tx, schema).with_capture(capture);
        super::watches::ReadRevocation::read_readers(&mut revocations, &mut c, redaction)?;
        readers_read = true;
    };
    if redacting {
        redaction.started.fetch_add(1, Ordering::SeqCst);
    }
    let pending = watch_fence
        .as_ref()
        .map(|watches| super::watches::begin_pending(watches, &revocations, &peers))
        .unwrap_or_default();
    let result = commit(tx, fence, redaction, recovery);
    let may_have_committed = !matches!(result, Err(JobError::Known(_)));
    if redacting {
        let started = redaction.started.load(Ordering::SeqCst);
        if may_have_committed {
            let item_delete = outcome
                .events
                .iter()
                .any(|event| matches!(event.body, EventBody::ItemDeleted { .. }));
            if !item_delete
                || revocations
                    .iter()
                    .any(|(_, change)| matches!(change, super::watches::ReadRevocation::Board(_)))
            {
                redaction
                    .committed_except_item_deletes
                    .store(started, Ordering::SeqCst);
            }
            redaction.committed.store(started, Ordering::SeqCst);
        }
        redaction.finished.store(started, Ordering::SeqCst);
        redaction.settled.notify_waiters();
    }
    for (watch, marked, seqs) in pending {
        watch.finish_end(marked, may_have_committed, &seqs);
    }
    drop(watch_fence);
    result?;
    // Exact for this write: only the single writer thread raises `started`.
    outcome.generation = redaction.started.load(Ordering::SeqCst);
    if let Some(ts) = pruned_at {
        last_pruned.store(ts, Ordering::Relaxed);
    }
    Ok(outcome)
}

/// Each writer job checks its fence and records any replay requirement
/// before it releases visibility watches and redaction readers.
pub(super) fn commit(
    mut tx: super::client::Tx<'_>,
    fence: &WriteFence,
    redaction: &super::watches::RedactionState,
    recovery: &Recovery,
) -> Result<(), JobError> {
    #[cfg(not(feature = "pg-tests"))]
    let _ = redaction;
    unfenced(fence)?;
    #[cfg(feature = "pg-tests")]
    fence.pause_at_barrier();
    check_workspace_lock(&mut tx, fence)?;
    #[cfg(feature = "pg-tests")]
    fence.pause_post_probe();
    unfenced(fence)?;
    let uncertain = || {
        recovery.issued.fetch_add(1, Ordering::SeqCst);
        JobError::Uncertain
    };
    #[cfg(feature = "pg-tests")]
    if redaction.take_probe(super::watches::PROBE_ROLLBACK) {
        drop(tx);
        return Err(JobError::Known(StoreError::Unavailable(
            "PostgreSQL transaction rolled back".into(),
        )));
    }
    #[cfg(feature = "pg-tests")]
    if redaction.take_probe(super::watches::PROBE_UNCERTAIN_ROLLBACK) {
        tx.rollback().map_err(error)?;
        return Err(uncertain());
    }
    tx.commit_bounded().map_err(|pg_err| {
        if is_confirmed_rollback_sqlstate(
            pg_err.code(),
            pg_err.as_db_error().and_then(DbError::parsed_severity),
        ) {
            JobError::Known(error(pg_err))
        } else {
            uncertain()
        }
    })?;
    #[cfg(feature = "pg-tests")]
    if redaction.take_probe(super::watches::PROBE_UNCERTAIN) {
        return Err(uncertain());
    }
    Ok(())
}

/// Returns `true` only when a PostgreSQL `COMMIT` error has parsed severity
/// `ERROR` and a SQLSTATE that confirms rollback (serialization
/// failure, deadlock, integrity constraint violation, aborted-tx state,
/// or lock timeout). A COMMIT cancel leaves the outcome unknown.
/// Connection-class (`08xxx`), shutdown
/// (`57P0x`), `FATAL`/`PANIC`, internal, unknown, and codeless I/O errors
/// return `false` so callers treat the outcome as uncertain (fail-closed).
pub(super) fn is_confirmed_rollback_sqlstate(
    code: Option<&SqlState>,
    severity: Option<Severity>,
) -> bool {
    let Some(code) = code else {
        return false;
    };
    if severity != Some(Severity::Error) {
        return false;
    }
    let s = code.code();
    matches!(s, "40001" | "40P01" | "25P02" | "25P03" | "55P03") || s.starts_with("23")
}

/// Checks the write fence. A fenced store returns the fixed text and
/// writes nothing. Called at each retry attempt and before COMMIT
/// (submission awaits [`WriteFence::wait`] in biased select).
pub(super) fn unfenced(fence: &WriteFence) -> Result<()> {
    if fence.is_tripped() {
        return Err(StoreError::Unavailable(super::FENCED.into()));
    }
    Ok(())
}

pub(super) fn clock_override(clock: &AtomicI64) -> Option<Timestamp> {
    let time = clock.load(Ordering::Relaxed);
    (time != i64::MIN).then_some(Timestamp(time))
}

/// Checks scoped replay credentials against the request and daemon clocks.
pub(crate) fn authorize_write(c: &mut Conn<'_, '_>, ctx: &WriteCtx) -> Result<Timestamp> {
    let clock = read_clock(c);
    authorize_at(c, ctx, clock)
}

fn read_clock(c: &Conn<'_, '_>) -> Timestamp {
    c.test_clock
        .and_then(clock_override)
        .unwrap_or_else(Timestamp::now)
}

pub(super) fn authorize_reader(c: &mut Conn<'_, '_>, actor: &ActorRef) -> Result<()> {
    let now = read_clock(c);
    authorize_actor(c, actor, now)
}

pub(super) fn authorize_reader_at(
    c: &mut Conn<'_, '_>,
    actor: &ActorRef,
    now: Timestamp,
) -> Result<()> {
    let effective = now.max(read_clock(c));
    authorize_actor(c, actor, effective)
}

fn authorize_at(c: &mut Conn<'_, '_>, ctx: &WriteCtx, clock: Timestamp) -> Result<Timestamp> {
    let now = ctx.now.max(clock);
    authorize_actor(c, &ctx.actor, now)?;
    Ok(now)
}

fn authorize_actor(c: &mut Conn<'_, '_>, actor: &ActorRef, now: Timestamp) -> Result<()> {
    let ActorRef::Agent {
        agent,
        token_digest,
    } = actor
    else {
        return Ok(());
    };
    let valid = c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.agents WHERE id=$1 AND state='active' AND token_sha256=$2 \
         AND (expires_at IS NULL OR expires_at>$3))",
        &[
            &agent.id.to_string(),
            &token_digest.as_bytes().as_slice(),
            &now.0,
        ],
    )?;
    if valid {
        Ok(())
    } else {
        Err(StoreError::Unauthorized)
    }
}

fn replay(c: &mut Conn<'_, '_>, ctx: &WriteCtx) -> Result<Option<Outcome>> {
    let Some(idem) = &ctx.idempotency else {
        return Ok(None);
    };
    let agent = ctx
        .actor
        .id()
        .filter(|_| !ctx.actor.is_local_admin())
        .ok_or_else(|| StoreError::Invalid("local administration cannot use idempotency".into()))?;
    let Some(row) = super::ops::idempotency_row(c, agent, &idem.key, ctx.now)? else {
        return Ok(None);
    };
    if col::<&str>(&row, 0)? != idem.method || col::<&str>(&row, 1)? != idem.fingerprint.to_string()
    {
        return Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused));
    }
    let value = hosted::plain(col(&row, 2)?)?;
    super::ops::items::check_replay(&idem.method, &value)?;
    Ok(Some(Outcome {
        erasure: None,
        value,
        events: Vec::new(),
        inbox_events: Vec::new(),
        cursor: col::<&str>(&row, 3)?.parse().map_err(invalid)?,
        inbox_cursor: col::<Option<&str>>(&row, 4)?
            .map(|cursor| cursor.parse().map_err(invalid))
            .transpose()?,
        replayed: true,
        checkpoint: false,
        generation: 0,
    }))
}

/// The state of one write: its transaction, caller and events.
pub(crate) struct Mutation<'a, 'c> {
    pub(crate) c: Conn<'a, 'c>,
    pub(crate) ctx: &'a WriteCtx,
    /// The time of active-agent and expiry checks: `ctx.now.max` of the
    /// clock read under the workspace write lock. Recorded timestamps use
    /// `ctx.now`.
    pub(crate) now_at_write: Timestamp,
    pub(crate) events: Vec<Arc<Event>>,
    pub(crate) inbox_events: Vec<Arc<board_core::InboxEvent>>,
    /// Board grants checked by the operation, with `true` for admin checks.
    pub(crate) admin_grants_only: bool,
    pub(crate) checked_boards: Vec<(BoardId, bool)>,
    /// Dependency endpoints checked by the operation, with their boards.
    pub(crate) checked_ends: Vec<(BoardId, ItemId)>,
    /// The `mentioned` notices that the events of this write sent or dropped.
    pub(crate) mention_notices: Vec<board_core::MentionNotice>,
    /// Boards of the blockers of each dependent, as the write saw them.
    pub(crate) blocker_boards: BTreeMap<TaskId, BTreeSet<BoardId>>,
    /// What the notices of the next events of an item read besides the
    /// event, by item and kind (see [`super::notify::Notice`]).
    pub(crate) notices: Vec<(ItemId, EventKind, super::notify::Notice)>,
    /// True when this write redacts stored comment/item/board text.
    pub(crate) checkpoint: bool,
    /// Agents whose credentials or active state were revoked by this write.
    pub(crate) revoked_agents: Vec<AgentId>,
    pub(crate) deleted_board_grants: Vec<(AgentId, BoardId)>,
}

/// The lengths of the staged event vectors of a write at one point.
/// A write that rolls back to a savepoint cuts them back to it, so
/// that nothing staged after the savepoint is published on COMMIT.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StagedMark {
    events: usize,
    inbox_events: usize,
    mention_notices: usize,
}

/// Boards of the blockers of a task, read from the dependency table.
pub(crate) fn blocker_boards(c: &mut Conn<'_, '_>, task: TaskId) -> Result<BTreeSet<BoardId>> {
    c.rows(
        "SELECT DISTINCT i.board_id FROM @.task_deps d JOIN @.items i ON i.id=d.depends_on \
         WHERE d.task=$1",
        &[&task.to_string()],
    )?
    .iter()
    .map(|row| col::<&str>(row, 0)?.parse().map_err(invalid))
    .collect()
}

impl Mutation<'_, '_> {
    /// Marks the staged event vectors. Call it right before a savepoint.
    pub(crate) fn staged_mark(&self) -> StagedMark {
        StagedMark {
            events: self.events.len(),
            inbox_events: self.inbox_events.len(),
            mention_notices: self.mention_notices.len(),
        }
    }

    /// Drops what the write staged after `mark`. Call it on every path
    /// that rolls back to the savepoint that `mark` precedes.
    pub(crate) fn rollback_staged(&mut self, mark: StagedMark) {
        self.events.truncate(mark.events);
        self.inbox_events.truncate(mark.inbox_events);
        self.mention_notices.truncate(mark.mention_notices);
    }

    /// Adds the boards of the task's current blockers to the write's record.
    pub(crate) fn remember_blocker_boards(&mut self, task: TaskId) -> Result<()> {
        if self.admin_grants_only {
            let boards = blocker_boards(&mut self.c, task)?;
            self.blocker_boards.entry(task).or_default().extend(boards);
        }
        Ok(())
    }

    /// Adds the blocker boards of every task that depends on the blocker.
    pub(crate) fn remember_dependent_boards(&mut self, blocker: TaskId) -> Result<()> {
        if !self.admin_grants_only {
            return Ok(());
        }
        let rows = self.c.rows(
            "SELECT task FROM @.task_deps WHERE depends_on=$1 ORDER BY task",
            &[&blocker.to_string()],
        )?;
        for row in &rows {
            self.remember_blocker_boards(col::<&str>(row, 0)?.parse().map_err(invalid)?)?;
        }
        Ok(())
    }

    /// Records what the notice of the next `kind` event of `item` reads
    /// besides the event: the next such event takes it.
    pub(crate) fn expect_notice(
        &mut self,
        (item, kind): (ItemId, EventKind),
        notice: super::notify::Notice,
    ) {
        self.notices.push((item, kind, notice));
    }

    /// Appends an event to the log in this transaction.
    pub(crate) fn emit(&mut self, board: Option<BoardId>, mut body: EventBody) -> Result<()> {
        let tag = EventTag(rand::random());
        if let EventBody::AgentRegistered { agent } | EventBody::AgentUpdated { agent } = &mut body
        {
            agent.delivery_channels.clear();
        }
        let mut json = serde_json::to_value(&body).map_err(json_error)?;
        board_core::strip_agent_presence(&mut json);
        body = serde_json::from_value(json.clone()).map_err(json_error)?;
        let actor = self.ctx.actor.id();
        let actor_parent: Option<AgentId> = match actor {
            Some(actor) => parsed(
                &self.c.row(
                    "SELECT parent FROM @.agents WHERE id=$1",
                    &[&actor.to_string()],
                )?,
                0,
            )?,
            None => None,
        };
        let via = self
            .ctx
            .actor
            .is_on_behalf_of()
            .then_some(board_core::EventVia::LocalAdmin);
        let seq: i64 = col(
            &self
                .c
                .row("SELECT COALESCE(MAX(seq), 0) + 1 FROM @.events", &[])?,
            0,
        )?;
        let client_session = self.ctx.stored_client_session();
        #[rustfmt::skip]
        let params: Params<'_> = &[
            &seq, &i64::from(tag.0), &self.ctx.now.0, &board.map(|board| board.to_string()),
            &actor.map(|actor| actor.to_string()), &self.ctx.actor.name(),
            &actor_parent.map(|parent| parent.to_string()),
            &via.as_ref().map(enum_text).transpose()?,
            &self.ctx.stored_surface().map(board_core::Surface::as_str), &client_session,
            &body.kind().as_str(), &encode(&json["data"])?,
        ];
        self.c.exec(
            "INSERT INTO @.events(seq,tag,at,board_id,actor,actor_name,actor_parent,via,surface,\
             client_session,kind,data) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            params,
        )?;
        insert_event_scopes(&mut self.c, vec![(seq, body.board_scope(board))])?;
        if let Some(board) = board {
            self.board_side_effects(board, &body)?;
        }
        let event = Event {
            seq: Seq(unsigned(seq)?),
            tag,
            at: self.ctx.now,
            actor,
            actor_name: self.ctx.actor.name().to_owned(),
            actor_parent,
            via,
            board,
            item: None,
            body,
            surface: self.ctx.stored_surface(),
            client_session: client_session.map(str::to_owned),
            redacted: false,
        };
        super::notify::notify(self, &event)?;
        self.events.push(Arc::new(event));
        Ok(())
    }

    /// The instruction revision of a new board or of an instructions change.
    /// The inbox notices of the event follow it (see `notify`).
    fn board_side_effects(&mut self, board_id: BoardId, body: &EventBody) -> Result<()> {
        let changed = matches!(body, EventBody::BoardUpdated { fields, .. }
            if fields.iter().any(|field| field == "instructions"));
        if !changed && !matches!(body, EventBody::BoardCreated { .. }) {
            return Ok(());
        }
        let board: Board = self.c.data("boards", board_id, "board")?;
        let actor = self.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
        self.c.exec(
            "INSERT INTO @.instruction_revisions(board,version,text,created_at,created_by) \
             VALUES($1,$2,$3,$4,$5)",
            &[
                &board_id.to_string(),
                &integer(board.instructions_version)?,
                &board.instructions.as_str(),
                &self.ctx.now.0,
                &actor.to_string(),
            ],
        )?;
        Ok(())
    }
}

/// Writes the `event_scope_boards` rows of events that this transaction
/// inserted: one row for each distinct board of a scope, and none for
/// an empty scope.
pub(crate) fn insert_event_scopes(
    c: &mut Conn<'_, '_>,
    scopes: Vec<(i64, Vec<BoardId>)>,
) -> Result<()> {
    let (mut seqs, mut boards) = (Vec::new(), Vec::new());
    for (seq, mut scope) in scopes {
        scope.sort_unstable();
        scope.dedup();
        for board in scope {
            seqs.push(seq);
            boards.push(board.to_string());
        }
    }
    if seqs.is_empty() {
        return Ok(());
    }
    c.exec(
        "INSERT INTO @.event_scope_boards(seq,board_id) SELECT u.s,u.b \
         FROM unnest($1::int8[],$2::text[]) AS u(s,b)",
        &[&seqs, &boards],
    )?;
    Ok(())
}

/// Rejects filters whose membership predicate this backend cannot apply.
pub(crate) fn check_event_filter(filter: &board_store::EventFilter) -> Result<()> {
    if filter.member.is_some() {
        return Err(deferred("member-scoped event reads"));
    }
    Ok(())
}

/// Events after `after`, in log order.
pub(crate) fn events(
    c: &mut Conn<'_, '_>,
    after: u64,
    filter: &board_store::EventFilter,
    limit: u32,
) -> Result<Vec<Arc<Event>>> {
    if limit == 0 || limit > 500 {
        return Err(StoreError::Invalid("event limit must be 1 to 500".into()));
    }
    let (after, limit) = (integer(after)?, i64::from(limit));
    let item = filter.item.map(|id| id.to_string());
    let boards: Vec<String> = filter.boards.iter().map(ToString::to_string).collect();
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&after, &limit];
    let mut sql = match boards.as_slice() {
        [board] => {
            params.push(board);
            format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE seq>$1 AND board_id=$3")
        }
        // Cap the work per board before the global sort. Use this scan for short lists only.
        [_, _, ..] if boards.len() <= 4 && item.is_none() => {
            params.push(&boards);
            format!(
                "SELECT {EVENT_COLUMNS} FROM \
                 (SELECT DISTINCT id COLLATE pg_catalog.\"C\" FROM unnest($3::text[]) AS ids(id)) AS boards \
                 CROSS JOIN LATERAL (SELECT {EVENT_COLUMNS} FROM @.events \
                 WHERE seq>$1 AND board_id=boards.id ORDER BY seq LIMIT $2) AS e"
            )
        }
        [] => format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE seq>$1"),
        _ => {
            params.push(&boards);
            format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE seq>$1 AND board_id=ANY($3)")
        }
    };
    if let Some(item) = &item {
        let param = params.len() + 1;
        params.push(item);
        write!(sql, " AND item_id=${param}").map_err(invalid)?;
    }
    sql.push_str(" ORDER BY seq LIMIT $2");
    let rows = c.rows(&sql, &params)?;
    let mut events = rows.iter().map(event).collect::<Result<Vec<_>>>()?;
    super::ops::items::hydrate_comment_events(c, &mut events, None)?;
    Ok(events.into_iter().map(Arc::new).collect())
}

/// The columns that [`event`] reads, in its order.
pub(crate) const EVENT_COLUMNS: &str = "seq,tag,at,board_id,item_id,actor,actor_name,actor_parent,via,surface,client_session,redacted,kind,data";

/// One event from a row of [`EVENT_COLUMNS`].
pub(crate) fn event(row: &Row) -> Result<Event> {
    let kind: &str = col(row, 12)?;
    Ok(Event {
        seq: Seq(unsigned(col(row, 0)?)?),
        tag: EventTag(u32::try_from(col::<i64>(row, 1)?).map_err(invalid)?),
        at: Timestamp(col(row, 2)?),
        board: parsed(row, 3)?,
        item: parsed(row, 4)?,
        actor: parsed(row, 5)?,
        actor_name: col(row, 6)?,
        actor_parent: parsed(row, 7)?,
        via: col::<Option<&str>>(row, 8)?.map(|via| match via {
            "local_admin" => board_core::EventVia::LocalAdmin,
            _ => board_core::EventVia::Unknown,
        }),
        surface: col::<Option<&str>>(row, 9)?.map(board_core::Surface::parse),
        client_session: col(row, 10)?,
        redacted: col::<i64>(row, 11)? == 1,
        body: EventBody::decode(kind, decode(col(row, 13)?)?)
            .map_err(json_error)?
            .ok_or_else(|| StoreError::Internal("unknown stored event".into()))?,
    })
}

#[cfg(test)]
mod tests {
    /// A fence set before the first attempt, or between two attempts,
    /// ends a job with the fixed text and runs no further attempt.
    #[test]
    fn a_fence_stops_a_job_at_its_start_and_before_a_retry() {
        use crate::lock::WriteFence;

        use board_store::StoreError;

        let fenced = |result: super::Result<(), super::JobError>| matches!(result, Err(super::JobError::Known(StoreError::Unavailable(text))) if text == super::super::FENCED);
        let (fence, mut runs) = (WriteFence::new(), 0);
        fence.trip();
        let result = super::super::retried(&fence, || {
            runs += 1;
            Ok(())
        });
        assert!(fenced(result) && runs == 0);
        let (fence, mut runs) = (WriteFence::new(), 0);
        let result = super::super::retried(&fence, || {
            runs += 1;
            fence.trip();
            Err(StoreError::Unavailable(super::super::RETRY.into()).into())
        });
        assert!(fenced(result) && runs == 1);
        let (fence, mut runs) = (WriteFence::new(), 0);
        let result = super::super::retried::<()>(&fence, || {
            runs += 1;
            Err(super::JobError::Uncertain)
        });
        assert!(matches!(result, Err(super::JobError::Uncertain)) && runs == 1);
    }

    /// Every label passed to `deferred` is a public name: words and spaces,
    /// never an identifier with an underscore.
    #[test]
    fn deferred_labels_are_public_names() {
        fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    out.push(path);
                }
            }
        }
        let mut all = Vec::new();
        files(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut all,
        );
        let mut seen = 0;
        for path in all {
            for part in std::fs::read_to_string(&path)
                .unwrap()
                .split("deferred(\"")
                .skip(1)
            {
                let label = part.split('"').next().unwrap();
                seen += 1;
                assert!(
                    !label.is_empty()
                        && label
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == ' ' || c == '-'),
                    "{}: label {label:?} is not a public name",
                    path.display()
                );
            }
        }
        assert_eq!(seen, 2, "found {seen} labels");
    }

    #[test]
    fn commit_error_classifier_treats_only_definite_rollbacks_as_rolled_back() {
        use super::is_confirmed_rollback_sqlstate;
        use postgres::error::{Severity, SqlState};

        // Definite server-side rollbacks (non-FATAL).
        for code in [
            SqlState::T_R_SERIALIZATION_FAILURE,
            SqlState::T_R_DEADLOCK_DETECTED,
            SqlState::UNIQUE_VIOLATION,
            SqlState::FOREIGN_KEY_VIOLATION,
            SqlState::CHECK_VIOLATION,
            SqlState::IN_FAILED_SQL_TRANSACTION,
            SqlState::LOCK_NOT_AVAILABLE,
        ] {
            assert!(
                is_confirmed_rollback_sqlstate(Some(&code), Some(Severity::Error)),
                "{code:?} must classify as confirmed rollback"
            );
        }

        // Uncertain / connection / shutdown / FATAL / codeless failures.
        assert!(!is_confirmed_rollback_sqlstate(None, None));
        for code in [
            SqlState::QUERY_CANCELED,
            SqlState::CONNECTION_FAILURE,
            SqlState::CONNECTION_DOES_NOT_EXIST,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::CRASH_SHUTDOWN,
            SqlState::CANNOT_CONNECT_NOW,
            SqlState::INTERNAL_ERROR,
        ] {
            assert!(
                !is_confirmed_rollback_sqlstate(Some(&code), Some(Severity::Error)),
                "{code:?} must classify as uncertain"
            );
        }
        assert!(
            !is_confirmed_rollback_sqlstate(
                Some(&SqlState::T_R_SERIALIZATION_FAILURE),
                Some(Severity::Fatal)
            ),
            "FATAL severity must classify as uncertain"
        );
        assert!(
            !is_confirmed_rollback_sqlstate(
                Some(&SqlState::UNIQUE_VIOLATION),
                Some(Severity::Panic)
            ),
            "PANIC severity must classify as uncertain"
        );
        assert!(!is_confirmed_rollback_sqlstate(
            Some(&SqlState::T_R_SERIALIZATION_FAILURE),
            None
        ));
    }
}
