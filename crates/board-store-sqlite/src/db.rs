use crate::{Outcome, Result};
use board_core::{
    Agent, AgentId, AgentRef, Board, BoardId, BoardSlug, Color, ConflictReason, Cursor, Event,
    EventBody, EventTag, Fingerprint, ItemCard, ItemDetail, ItemId, ItemKey, ItemKind, ItemMention,
    Label, MentionOccurrence, MentionSource, ProjectId, Seq, Status, StoreId, SubscriptionLevel,
    SubscriptionRef, TaskId, Timestamp,
};
use board_store::{StoreError, WriteCtx};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params, types::Value};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};

const BOARD_ALIASES_SCHEMA_VERSION: u32 = 25;
const BOARD_ALIAS_TRIGGERS_SCHEMA_VERSION: u32 = 26;

/// Migration 0027 adds aliases for a moved task's former board-local number and key.
const ITEM_ALIASES_SCHEMA_VERSION: u32 = 27;
/// Migration 0028 protects item key aliases on direct item writes.
const ITEM_KEY_ALIAS_TRIGGERS_SCHEMA_VERSION: u32 = 28;
/// Migration 0029 protects item key aliases from direct alias-table writes.
const ITEM_KEY_ALIAS_GUARD_TRIGGERS_SCHEMA_VERSION: u32 = 29;
/// Migration 0030 indexes the common `query_items` orders and predicates.
const QUERY_ITEMS_SCHEMA_VERSION: u32 = 30;
/// Migration 0031 indexes the `title`, `status_changed` and `completed` orders.
const QUERY_ITEMS_ORDERS_SCHEMA_VERSION: u32 = 31;
/// Migration 0032 adds comment thread replies and resolution.
const COMMENT_THREADS_SCHEMA_VERSION: u32 = 32;
/// Migration 0033 stores and backfills non-done child counts.
const OPEN_CHILD_COUNT_SCHEMA_VERSION: u32 = 33;
/// Migration 0034 records the client surface of events; comments keep theirs in `data`.
const WRITE_SURFACE_SCHEMA_VERSION: u32 = 34;
/// Migration 0035 materializes unique comment thread participants.
const COMMENT_THREAD_PARTICIPANTS_SCHEMA_VERSION: u32 = 35;
/// Migration 0036 adds an item's optional estimate and its order indexes.
const ITEM_ESTIMATE_SCHEMA_VERSION: u32 = 36;
/// Migration 0037 indexes the counts of grouped `query_items` and `facet_counts`.
const QUERY_GROUPS_INDEX_SCHEMA_VERSION: u32 = 37;
/// Migration 0038 adds comment edits, revisions, deletes and reactions.
const COMMENT_EDITS_SCHEMA_VERSION: u32 = 38;
/// Migration 0039 adds an item's optional due date and its order indexes.
const ITEM_DUE_SCHEMA_VERSION: u32 = 39;
/// Migration 0040 replaces the `0037` count index with one that a unified page
/// filtered on one owner also seeks on.
const QUERY_OWNER_RANK_INDEX_SCHEMA_VERSION: u32 = 40;
/// Migration 0041 indexes one agent's waits in the waiting order, so a page
/// of that order seeks to its token.
const WAITING_ORDER_INDEX_SCHEMA_VERSION: u32 = 41;
/// Migration 0042 changes nothing but the version: binaries from it on skip a
/// stored inbox event of a kind they do not know; a binary before it stops
/// its inbox replay at such a row, so it refuses the store instead.
const INBOX_EVENT_KINDS_SCHEMA_VERSION: u32 = 42;
/// Migration 0043 adds the delivery lane of each outbox row and a lane-aware
/// live head index.
const DELIVERY_LANES_SCHEMA_VERSION: u32 = 43;

/// Migration 0044 adds local wiki pages, retained revisions and vault usage.
pub(crate) const WIKI_SCHEMA_VERSION: u32 = 44;
/// Migration 0045 records the caller session reported through `Board-Session` on events.
pub(crate) const CLIENT_SESSION_SCHEMA_VERSION: u32 = 45;

/// Migration 0046 adds the `item_waits` table for multiple active waits per item.
pub(crate) const ITEM_WAITS_SCHEMA_VERSION: u32 = 46;

pub(crate) const FAVORITES_SCHEMA_VERSION: u32 = 47;

const EVENTS_ACTOR_SCHEMA_VERSION: u32 = 48;

/// Migration 0049 adds `event_scope_boards`, the boards of each event.
pub(crate) const EVENT_SCOPE_BOARDS_SCHEMA_VERSION: u32 = 49;

const BOARD_APPEARANCE_SCHEMA_VERSION: u32 = 50;

/// Migration 0051 adds `project_milestones` and `items.milestone_id`.
pub(crate) const PROJECT_MILESTONES_SCHEMA_VERSION: u32 = 51;

const PROJECT_APPEARANCE_SCHEMA_VERSION: u32 = 52;
const OWNER_ASSIGNMENT_SCHEMA_VERSION: u32 = 53;
pub(crate) const BOARD_ORDER_SCHEMA_VERSION: u32 = 54;

/// Latest SQLite schema version understood by this backend.
pub(crate) const CURRENT_SCHEMA_VERSION: u32 = BOARD_ORDER_SCHEMA_VERSION;

/// The message the `0026` triggers raise when a write would make a board's
/// current slug another board's alias.
const SLUG_RESERVED_ABORT: &str = "slug_reserved";
/// The message the `0028` and `0029` triggers raise on a key reservation.
const ITEM_KEY_EXISTS_ABORT: &str = "key_exists";

#[expect(
    clippy::needless_pass_by_value,
    reason = "Owned error adapter is passed directly to map_err."
)]
pub(crate) fn error(error: rusqlite::Error) -> StoreError {
    if matches!(
        error.sqlite_error_code(),
        Some(
            rusqlite::ErrorCode::DatabaseBusy
                | rusqlite::ErrorCode::DatabaseLocked
                | rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::DiskFull
                | rusqlite::ErrorCode::SystemIoFailure
        )
    ) {
        StoreError::Unavailable(error.to_string())
    } else {
        StoreError::Internal(error.to_string())
    }
}
pub(crate) fn unsigned(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(e),
        )
    })
}
pub(crate) fn integer(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(invalid)
}
#[expect(
    clippy::needless_pass_by_value,
    reason = "Owned error adapter is passed directly to map_err."
)]
pub(crate) fn json_error(error: serde_json::Error) -> StoreError {
    StoreError::Internal(error.to_string())
}
pub(crate) fn invalid(error: impl std::fmt::Display) -> StoreError {
    StoreError::Invalid(error.to_string())
}
pub(crate) fn encode(value: &impl Serialize) -> Result<String> {
    let mut projection = serde_json::to_value(value).map_err(json_error)?;
    strip_presence(&mut projection);
    serde_json::to_string(&projection).map_err(json_error)
}

/// Removes daemon-only presence from the agent references of a persisted
/// projection (see [`board_core::strip_agent_presence`]).
pub(crate) fn strip_presence(value: &mut serde_json::Value) {
    board_core::strip_agent_presence(value);
}
pub(crate) fn enum_text(value: &impl Serialize) -> Result<String> {
    serde_json::to_value(value)
        .map_err(json_error)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Internal("expected a leaf enum".into()))
}
pub(crate) fn decode<T: DeserializeOwned>(value: &str) -> Result<T> {
    serde_json::from_str(value).map_err(json_error)
}

/// What the open left for the writer after [`finish_pending_vacuum`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingVacuum {
    /// No marker, or the step finished.
    None,
    /// The vacuum ran, and the marker waits for a WAL truncate.
    Truncate,
    /// The vacuum did not run (a pending or failed truncate, low disk or an
    /// unknown size): the marker waits for the writer's next compaction.
    Compaction,
    /// The vacuum failed or used up its time budget: the marker waits for
    /// the writer's next compaction, after the back-off of one failure.
    Failed,
}

/// The time budget of one `VACUUM` on the writer. It is cooperative: the
/// rebuild stops after this time, plus SQLite's final copy of the rebuilt
/// pages and its commit, which no handler can stop and whose time grows with
/// the store. A write that arrives while it runs waits for it, so the budget
/// stays well under the 5 s busy timeout; it is about 5 times the measured
/// cost of an 81 MB store (about 420 ms).
pub(crate) const WRITER_VACUUM_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// The time budget of the `VACUUM` at open, cooperative as
/// [`WRITER_VACUUM_BUDGET`] is (the final copy and commit come after it). No write
/// waits yet, so it is longer than the writer's, and gives a store too large
/// for that budget a chance at each start; it is half of the client's 10 s
/// start stall.
pub(crate) const OPEN_VACUUM_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs the compaction that `meta.vacuum_pending` records, at open, before
/// any reader opens. Migration 0038 records it once: text that an older
/// binary freed with `secure_delete` off stays in free pages, where no
/// comment delete finds it. A comment, item or board delete and a revision
/// purge record it too, in their own transaction: a
/// compaction step removes leftover bytes after a delete. `VACUUM` rebuilds
/// the active database (outside any transaction), and a verified WAL
/// truncate then leaves no frame of the old pages. The marker goes only
/// after both, so a crash repeats the step at the next open; repeating it is
/// harmless.
///
/// It follows the writer's rules: a WAL truncate that an earlier process
/// left pending comes first (a new rewrite into a WAL that a reader holds
/// would only grow it), and each truncate waits at most 100 ms for readers.
/// When another process still reads the WAL, or a truncate fails, the
/// writer takes the truncate over as pending work, and removes the marker
/// once it succeeds or compacts after it. When the free disk is less than
/// twice the database plus the WAL, when a size is unknown, or when the
/// vacuum fails or uses up [`OPEN_VACUUM_BUDGET`], the store still opens and
/// the writer tries the compaction again later.
pub(crate) fn finish_pending_vacuum(
    conn: &mut Connection,
    path: &Path,
    hooks: &crate::CompactionHooks,
    budget: Duration,
) -> Result<(PendingVacuum, Option<String>)> {
    if !vacuum_pending(conn)? {
        return Ok((PendingVacuum::None, None));
    }
    if let Some(why) = open_truncate(conn, hooks, crate::OPEN_TRUNCATE_FIRST) {
        tracing::warn!("sqlite.vacuum.wal_busy: the writer compacts after its truncate");
        return Ok((PendingVacuum::Compaction, Some(why)));
    }
    match compact(conn, path, hooks, hooks.vacuum_budget(budget)) {
        Ok(None) => {}
        Ok(Some(why)) => return Ok((PendingVacuum::Compaction, Some(why))),
        Err(error) => {
            tracing::warn!(error = %error, "sqlite.compaction.failed");
            return Ok((PendingVacuum::Failed, Some(store_reason(&error))));
        }
    }
    if let Some(why) = checkpoint_done(truncate_wal_now(conn)) {
        tracing::warn!("sqlite.vacuum.wal_busy: the writer retries the truncate");
        return Ok((PendingVacuum::Truncate, Some(why)));
    }
    // The truncate after the marker removal: when it does not finish (a
    // reader came back, or an error), the writer's own truncate takes it.
    clear_vacuum_marker(conn)?;
    Ok(
        match open_truncate(conn, hooks, crate::OPEN_TRUNCATE_AFTER_MARKER) {
            None => (PendingVacuum::None, None),
            Some(why) => (PendingVacuum::Truncate, (why != "WAL busy").then_some(why)),
        },
    )
}

/// One-shot compaction for a stopped SQLite store; never migrates.
pub fn compact_pending(path: &Path, limit: Duration) -> std::result::Result<bool, String> {
    let sql = |e: rusqlite::Error| {
        e.sqlite_error()
            .map_or_else(|| "SQLite error".into(), ToString::to_string)
    };
    let mut conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(sql)?;
    conn.execute_batch(
        "PRAGMA busy_timeout=5000; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;",
    )
    .map_err(sql)?;
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(sql)?;
    if ver != i64::from(CURRENT_SCHEMA_VERSION) {
        return Err(format!("schema {ver} != {CURRENT_SCHEMA_VERSION}"));
    }
    if !vacuum_pending(&conn).map_err(|e| store_reason(&e))? {
        return Ok(true);
    }
    let wal = "PRAGMA journal_mode=WAL";
    let mode: String = conn.query_one(wal, [], |r| r.get(0)).map_err(sql)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err("WAL mode refused".into());
    }
    let hooks = crate::CompactionHooks::default();
    match finish_pending_vacuum(&mut conn, path, &hooks, limit).map_err(|e| store_reason(&e))? {
        (_, None) => Ok(true),
        (PendingVacuum::Failed, _) if hooks.budget_stops.load(Relaxed) > 0 => Ok(false),
        (_, Some(why)) => Err(why),
    }
}

fn store_reason(error: &StoreError) -> String {
    let (StoreError::Unavailable(s) | StoreError::Internal(s)) = error else {
        return "SQLite error".into();
    };
    match s.as_str() {
        "database disk image is malformed"
        | "database or disk is full"
        | "disk I/O error"
        | "database is locked"
        | "attempt to write a readonly database"
        | "unable to open database file"
        | "file is not a database"
        | "access permission denied"
        | "out of memory" => s.clone(),
        _ => "SQLite error".into(),
    }
}

/// One truncate at open; `None` when it finished, else its reason.
/// `at` names it for a test's one-time fault.
fn open_truncate(conn: &Connection, hooks: &crate::CompactionHooks, at: u8) -> Option<String> {
    checkpoint_done(if hooks.open_checkpoint_fault(at) {
        Err(StoreError::Unavailable("test fault: checkpoint I/O".into()))
    } else {
        truncate_wal_now(conn)
    })
}

/// Whether a truncate at open finished (`None`), else its reason.
fn checkpoint_done(result: Result<bool>) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => Some("WAL busy".into()),
        Err(error) => {
            tracing::warn!(error = %error, "sqlite.wal_checkpoint.failed");
            Some(store_reason(&error))
        }
    }
}

/// Whether `meta` holds the vacuum marker.
pub(crate) fn vacuum_pending(conn: &Connection) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='vacuum_pending')",
        [],
        |row| row.get(0),
    )
    .map_err(error)
}

/// Records the vacuum marker in the caller's write transaction: a write
/// that removed text leaves old bytes that only a compaction removes.
pub(crate) fn mark_vacuum_pending(conn: &Connection) -> Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO meta(key,value) VALUES('vacuum_pending','delete')")
        .map_err(error)?
        .execute([])
        .map_err(error)?;
    Ok(())
}

/// Runs `VACUUM` when the free disk (a test's value, else the file system's)
/// is at least what it needs: about twice the database (a temporary copy and
/// the rewrite in the WAL) plus the WAL that exists. Returns whether it ran.
/// It does not touch the marker or the WAL. It fails closed: when the WAL
/// size or the free disk is unknown, it skips. A skip logs the sizes only
/// (no path). A `VACUUM` whose rebuild uses up `budget` stops and rolls
/// back, and returns an error (see [`vacuum_within`]).
pub(crate) fn compact(
    conn: &mut Connection,
    path: &Path,
    hooks: &crate::CompactionHooks,
    budget: std::time::Duration,
) -> Result<Option<String>> {
    let size: u64 = conn
        .query_row(
            "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
            [],
            |row| unsigned(row, 0),
        )
        .map_err(error)?;
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let wal = if hooks.wal_size_fault() {
        Err(std::io::Error::other("test fault: WAL metadata"))
    } else {
        std::fs::metadata(wal)
    };
    let wal = match wal {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            tracing::warn!(
                db_bytes = size,
                error_kind = %error.kind(),
                "sqlite.compaction.wal_size_unknown: the marker stays and a later idle \
                 pass tries again"
            );
            return Ok(Some(format!("WAL size unknown: {}", error.kind())));
        }
    };
    let needed = size.saturating_mul(2).saturating_add(wal);
    let free = match hooks.free_disk() {
        Some(free) => Ok(free),
        None => free_disk(path, hooks),
    };
    let free = match free {
        Ok(free) => free,
        Err(error) => {
            tracing::warn!(
                db_bytes = size,
                wal_bytes = wal,
                error = %error,
                "sqlite.compaction.free_disk_unknown: the marker stays and a later idle \
                 pass tries again"
            );
            return Ok(Some(format!("free disk unknown: {error}")));
        }
    };
    if free < needed {
        tracing::warn!(
            db_bytes = size,
            wal_bytes = wal,
            free_bytes = free,
            "sqlite.compaction.low_disk: free disk is less than twice the database \
             plus the WAL; the marker stays and a later idle pass tries again"
        );
        return Ok(Some("too little free disk".into()));
    }
    vacuum_within(conn, hooks, budget, size)?;
    Ok(None)
}

/// Unfinished `VACUUM` attempts in a row (budget stops or other errors)
/// after which a budget stop logs one maintenance warning
/// (`sqlite.compaction.over_budget_repeated`).
const OVER_BUDGET_WARNING_UNFINISHED: u64 = 3;

/// Runs `VACUUM` with a cooperative time budget: a progress handler stops
/// the rebuild once the budget is spent, and SQLite rolls it back, so the
/// database stays as it was. The handler checks the clock only while
/// `VACUUM` rebuilds the tables: SQLite's final copy of the rebuilt pages
/// and its commit run to their end, so a run can take the budget plus that
/// copy and commit, whose time grows with the store. Attempts in a row that
/// do not finish (a budget stop or any other error) are counted; the first
/// budget stop at three or more logs one maintenance warning for that run,
/// and only a finished `VACUUM` resets the count.
fn vacuum_within(
    conn: &mut Connection,
    hooks: &crate::CompactionHooks,
    budget: std::time::Duration,
    db_bytes: u64,
) -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let start = std::time::Instant::now();
    let at = start + budget;
    // Disarmed first after the run: a handler that a failed removal leaves
    // then never stops a later statement of the writer.
    let armed = Arc::new(AtomicBool::new(true));
    let handler = Arc::clone(&armed);
    conn.progress_handler(
        1_000,
        Some(move || handler.load(Ordering::Acquire) && std::time::Instant::now() >= at),
    )
    .map_err(error)?;
    // A test fault fails this `VACUUM` as an I/O error would, so it takes
    // the same path below as a real error.
    let result = if hooks.vacuum_fault() {
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
            Some("test fault: VACUUM fails".into()),
        ))
    } else {
        conn.execute_batch("VACUUM")
    };
    armed.store(false, Ordering::Release);
    if let Err(error) = conn.progress_handler(0, None::<fn() -> bool>) {
        tracing::warn!(error = %error, "sqlite.compaction.budget_handler_not_removed");
    }
    match result {
        Ok(()) => {
            hooks.budget_stops.store(0, Ordering::Relaxed);
            hooks.unfinished.store(0, Ordering::Relaxed);
            hooks
                .over_budget_warned_in_run
                .store(false, Ordering::Relaxed);
            Ok(())
        }
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => {
            let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
            let stops = hooks.budget_stops.fetch_add(1, Ordering::Relaxed) + 1;
            let unfinished = hooks.unfinished.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(
                db_bytes,
                budget_ms,
                elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
                stops,
                unfinished,
                "sqlite.compaction.over_budget: the VACUUM rebuild stopped at its budget and \
                 rolled back; the marker stays"
            );
            if unfinished >= OVER_BUDGET_WARNING_UNFINISHED
                && !hooks
                    .over_budget_warned_in_run
                    .swap(true, Ordering::Relaxed)
            {
                // Sizes and the counts only: no path, key or text.
                tracing::warn!(
                    db_bytes,
                    budget_ms,
                    unfinished,
                    stops,
                    "sqlite.compaction.over_budget_repeated: the VACUUM did not finish \
                     several times in a row and stopped at its time budget, so old bytes of deleted text stay in free \
                     pages; after three budget stops the writer stops trying until the next start, \
                     and a VACUUM of the store while boardd is stopped removes them"
                );
                hooks.over_budget_warned();
            }
            Err(StoreError::Unavailable(
                "VACUUM used up its time budget".into(),
            ))
        }
        Err(e) => {
            hooks.unfinished.fetch_add(1, Ordering::Relaxed);
            Err(error(e))
        }
    }
}

/// The bytes free to this process on the file system of `path`. A
/// `statvfs` error (or a test's, in place of the call's result) is an
/// error: the caller fails closed.
fn free_disk(path: &Path, hooks: &crate::CompactionHooks) -> nix::Result<u64> {
    let stat = if hooks.free_disk_fault() {
        Err(nix::errno::Errno::EIO)
    } else {
        nix::sys::statvfs::statvfs(path)
    };
    let stat = stat?;
    Ok(
        u64::try_from(u128::from(stat.blocks_available()) * u128::from(stat.fragment_size()))
            .unwrap_or(u64::MAX),
    )
}

/// Removes the vacuum marker.
pub(crate) fn clear_vacuum_marker(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM meta WHERE key='vacuum_pending'", [])
        .map_err(error)?;
    Ok(())
}

/// One `wal_checkpoint(TRUNCATE)`; whether it finished (no reader held it).
/// It waits at most 100 ms for readers, then restores the 5 s busy timeout:
/// a reader must not stall the writer or the open.
pub(crate) fn truncate_wal_now(conn: &Connection) -> Result<bool> {
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    });
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    result.map(|busy| busy == 0).map_err(error)
}

pub(crate) fn migrate(conn: &mut Connection, path: &Path, existing_nonempty: bool) -> Result<()> {
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(error)?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::Unavailable(
            "database schema is newer than this binary".into(),
        ));
    }
    if version == CURRENT_SCHEMA_VERSION {
        return Ok(());
    }
    if (8..CURRENT_SCHEMA_VERSION).contains(&version) {
        if existing_nonempty {
            let backup = format!("{}.pre-{}.bak", path.display(), version + 1);
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        if version == 8 {
            apply_dependencies_v9(&tx)?;
        }
        apply_latest_migrations(&tx, version.max(9))?;
        return tx.commit().map_err(error);
    }
    if version == 7 {
        if existing_nonempty {
            let backup = format!("{}.pre-8.bak", path.display());
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        return tx.commit().map_err(error);
    }
    if version == 6 {
        if existing_nonempty {
            let backup = format!("{}.pre-7.bak", path.display());
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0007_pull_requests.sql"))
            .map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        return tx.commit().map_err(error);
    }
    if version == 5 {
        if existing_nonempty {
            let backup = format!("{}.pre-6.bak", path.display());
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0006_subscribers.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0007_pull_requests.sql"))
            .map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        return tx.commit().map_err(error);
    }
    if version == 4 {
        if existing_nonempty {
            let backup = format!("{}.pre-5.bak", path.display());
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0005_delivery.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0006_subscribers.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0007_pull_requests.sql"))
            .map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        return tx.commit().map_err(error);
    }
    if version == 3 {
        if existing_nonempty {
            let backup = format!("{}.pre-4.bak", path.display());
            let partial = format!("{backup}.partial");
            match std::fs::remove_file(&partial) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
            }
            conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
            std::fs::rename(&partial, &backup)
                .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
        }
        let tx = conn.transaction().map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0004_inbox.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0005_delivery.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0006_subscribers.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0007_pull_requests.sql"))
            .map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        return tx.commit().map_err(error);
    }
    if existing_nonempty {
        let backup = format!("{}.pre-3.bak", path.display());
        let partial = format!("{backup}.partial");
        match std::fs::remove_file(&partial) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(StoreError::Unavailable(format!("migration backup: {e}"))),
        }
        conn.execute("VACUUM INTO ?", [&partial]).map_err(error)?;
        std::fs::rename(&partial, &backup)
            .map_err(|e| StoreError::Unavailable(format!("migration backup: {e}")))?;
    }
    // Foreign keys must be suspended before BEGIN to drop cyclic store_id tables.
    // The reset itself, including identity rotation and schema version, is atomic.
    conn.pragma_update(None, "foreign_keys", false)
        .map_err(error)?;
    let result = (|| {
        let tx = conn.transaction().map_err(error)?;
        tx.execute_batch("DROP TABLE IF EXISTS task_labels; DROP TABLE IF EXISTS task_links; DROP TABLE IF EXISTS comments; DROP TABLE IF EXISTS tasks; DROP TABLE IF EXISTS statuses; DROP TABLE IF EXISTS projects; DROP TABLE IF EXISTS events; DROP TABLE IF EXISTS idempotency; DROP TABLE IF EXISTS item_labels; DROP TABLE IF EXISTS item_links; DROP TABLE IF EXISTS item_watchers; DROP TABLE IF EXISTS items; DROP TABLE IF EXISTS labels; DROP TABLE IF EXISTS board_members; DROP TABLE IF EXISTS boards;").map_err(error)?;
        if version < 2 {
            tx.execute_batch(include_str!("../migrations/0002_agents.sql"))
                .map_err(error)?;
            tx.execute_batch("DROP TABLE task_labels; DROP TABLE task_links; DROP TABLE comments; DROP TABLE tasks; DROP TABLE statuses; DROP TABLE projects; DROP TABLE events; DROP TABLE idempotency;").map_err(error)?;
        }
        tx.execute_batch(include_str!("../migrations/0003_boards_items.sql"))
            .map_err(error)?;
        tx.execute("DELETE FROM meta WHERE key IN ('board_id','store_id')", [])
            .map_err(error)?;
        tx.execute(
            "INSERT INTO meta(key,value) VALUES('store_id',?)",
            [StoreId::new().to_string()],
        )
        .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0004_inbox.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0005_delivery.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0006_subscribers.sql"))
            .map_err(error)?;
        tx.execute_batch(include_str!("../migrations/0007_pull_requests.sql"))
            .map_err(error)?;
        apply_history_v8(&tx)?;
        apply_dependencies_v9(&tx)?;
        apply_latest_migrations(&tx, 9)?;
        tx.commit().map_err(error)
    })();
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(error)?;
    result
}

fn apply_history_v8(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0008_history.sql"))
        .map_err(error)?;
    backfill_event_projects(conn)
}

fn apply_dependencies_v9(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0009_dependencies.sql"))
        .map_err(error)
}

fn apply_delivery_recovery_v10(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0010_delivery_recovery.sql"))
        .map_err(error)
}

fn apply_owner_activity_v11(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0011_owner_activity.sql"))
        .map_err(error)
}

fn apply_board_roles_v12(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0012_board_roles.sql"))
        .map_err(error)
}

fn apply_subscription_levels_v13(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0013_subscription_levels.sql"))
        .map_err(error)
}

fn apply_item_fields_v14(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0014_item_fields.sql"))
        .map_err(error)
}

/// Applies `0018` (presence).
fn apply_presence_v18(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0018_presence.sql"))
        .map_err(error)
}

fn apply_waiting_on_v15(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0015_waiting_on.sql"))
        .map_err(error)
}

/// Applies `0016` (delegate identities), leaving the version for the final
/// migration step to record.
fn apply_delegate_identities_v16(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0016_delegates.sql"))
        .map_err(error)
}

/// Applies `0017` (attachments: the table and the per-board and per-item
/// counters, which start at 0).
fn apply_attachments_v17(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0017_attachments.sql"))
        .map_err(error)
}

/// Applies `0019` without backfilling historical text. Existing item and
/// comment text starts participating when it is next saved.
fn apply_mentions_v19(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0019_mentions.sql"))
        .map_err(error)
}

/// Applies `0020` (who last saved each title and
/// description, backfilled for sources holding occurrences) and records the
/// migration version.
fn apply_mention_sources_v20(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0020_mention_sources.sql"))
        .map_err(error)
}

/// Applies `0021` (task relations and status roles) and records the current
/// schema version. Lazy Duplicate statuses are created by the first mark.
fn apply_task_relations_v21(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0021_task_relations.sql"))
        .map_err(error)?;
    conn.pragma_update(None, "user_version", 21).map_err(error)
}

/// Applies `0022` (board watches).
fn apply_board_watches_v22(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0022_board_watches.sql"))
        .map_err(error)?;
    conn.pragma_update(None, "user_version", 22).map_err(error)
}

/// Applies `0023` (the unified column's index) and records schema version 23.
fn apply_unified_column_v23(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0023_unified_column.sql"))
        .map_err(error)?;
    conn.pragma_update(None, "user_version", 23).map_err(error)
}

/// Applies `0024` (event attribution) and records schema version 24.
fn apply_admin_attribution_v24(conn: &Connection) -> Result<()> {
    conn.execute_batch(include_str!("../migrations/0024_admin_attribution.sql"))
        .map_err(error)?;
    conn.pragma_update(None, "user_version", 24).map_err(error)
}

/// Applies every migration after schema version `from` (at least 9), in
/// order; the last one records the current version. Every upgrade path ends
/// here.
fn apply_latest_migrations(conn: &Connection, from: u32) -> Result<()> {
    if from < 10 {
        apply_delivery_recovery_v10(conn)?;
    }
    if from < 11 {
        apply_owner_activity_v11(conn)?;
    }
    if from < 12 {
        apply_board_roles_v12(conn)?;
    }
    if from < 13 {
        apply_subscription_levels_v13(conn)?;
    }
    if from < 14 {
        apply_item_fields_v14(conn)?;
    }
    if from < 15 {
        apply_waiting_on_v15(conn)?;
    }
    if from < 16 {
        apply_delegate_identities_v16(conn)?;
    }
    if from < 17 {
        apply_attachments_v17(conn)?;
    }
    if from < 18 {
        apply_presence_v18(conn)?;
    }
    if from < 19 {
        apply_mentions_v19(conn)?;
    }
    if from < 20 {
        apply_mention_sources_v20(conn)?;
    }
    if from < 21 {
        apply_task_relations_v21(conn)?;
    }
    if from < 22 {
        apply_board_watches_v22(conn)?;
    }
    if from < 23 {
        apply_unified_column_v23(conn)?;
    }
    if from < 24 {
        apply_admin_attribution_v24(conn)?;
    }
    if from < BOARD_ALIASES_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0025_board_aliases.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", BOARD_ALIASES_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < BOARD_ALIAS_TRIGGERS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0026_board_alias_triggers.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", BOARD_ALIAS_TRIGGERS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < ITEM_ALIASES_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0027_item_aliases.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", ITEM_ALIASES_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < ITEM_KEY_ALIAS_TRIGGERS_SCHEMA_VERSION {
        conn.execute_batch(include_str!(
            "../migrations/0028_item_key_alias_triggers.sql"
        ))
        .map_err(error)?;
        conn.pragma_update(None, "user_version", ITEM_KEY_ALIAS_TRIGGERS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < ITEM_KEY_ALIAS_GUARD_TRIGGERS_SCHEMA_VERSION {
        conn.execute_batch(include_str!(
            "../migrations/0029_item_key_alias_guard_triggers.sql"
        ))
        .map_err(error)?;
        conn.pragma_update(
            None,
            "user_version",
            ITEM_KEY_ALIAS_GUARD_TRIGGERS_SCHEMA_VERSION,
        )
        .map_err(error)?;
    }
    if from < QUERY_ITEMS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0030_query_items.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", QUERY_ITEMS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < QUERY_ITEMS_ORDERS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0031_query_items_orders.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", QUERY_ITEMS_ORDERS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < COMMENT_THREADS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0032_comment_threads.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", COMMENT_THREADS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < OPEN_CHILD_COUNT_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0033_open_child_count.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", OPEN_CHILD_COUNT_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < WRITE_SURFACE_SCHEMA_VERSION {
        // Only when missing: a file whose version was lowered by hand (the
        // upgrade tests do this) may already have the column.
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='surface')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !present {
            conn.execute_batch(include_str!("../migrations/0034_write_surface.sql"))
                .map_err(error)?;
        }
        conn.pragma_update(None, "user_version", WRITE_SURFACE_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < COMMENT_THREAD_PARTICIPANTS_SCHEMA_VERSION {
        conn.execute_batch(include_str!(
            "../migrations/0035_comment_thread_participants.sql"
        ))
        .map_err(error)?;
        conn.pragma_update(
            None,
            "user_version",
            COMMENT_THREAD_PARTICIPANTS_SCHEMA_VERSION,
        )
        .map_err(error)?;
    }
    if from < ITEM_ESTIMATE_SCHEMA_VERSION {
        // Only when missing, as for 0034: an upgrade test may lower the version by hand.
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='estimate')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !present {
            conn.execute_batch(include_str!("../migrations/0036_item_estimate.sql"))
                .map_err(error)?;
        }
        conn.pragma_update(None, "user_version", ITEM_ESTIMATE_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < QUERY_GROUPS_INDEX_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0037_query_groups_index.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", QUERY_GROUPS_INDEX_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < COMMENT_EDITS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0038_comment_edits.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", COMMENT_EDITS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < ITEM_DUE_SCHEMA_VERSION {
        // Only when missing, as for 0036: an upgrade test may lower the version by hand.
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='due')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !present {
            conn.execute_batch(include_str!("../migrations/0039_item_due.sql"))
                .map_err(error)?;
            // A card `due` that the backfill left out (not a valid date)
            // reads as no due date, and the next write of that item drops it.
            // Say so once, with a count and no values.
            let skipped: i64 = conn
                .query_row(
                    "SELECT count(*) FROM items WHERE json_type(card,'$.due') NOT IN ('null') AND due IS NULL",
                    [],
                    |row| row.get(0),
                )
                .map_err(error)?;
            if skipped > 0 {
                tracing::warn!(
                    cards = skipped,
                    "sqlite.migration.0039: cards with an invalid due date read as no due date"
                );
            }
        }
        conn.pragma_update(None, "user_version", ITEM_DUE_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < QUERY_OWNER_RANK_INDEX_SCHEMA_VERSION {
        conn.execute_batch(include_str!(
            "../migrations/0040_query_owner_rank_index.sql"
        ))
        .map_err(error)?;
        conn.pragma_update(None, "user_version", QUERY_OWNER_RANK_INDEX_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < WAITING_ORDER_INDEX_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0041_waiting_order_index.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", WAITING_ORDER_INDEX_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < INBOX_EVENT_KINDS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0042_inbox_event_kinds.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", INBOX_EVENT_KINDS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < DELIVERY_LANES_SCHEMA_VERSION {
        // As for `0039`: a database that already has the column (one an
        // older test stepped down without the 43 → 42 step) keeps it.
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('deliveries') WHERE name='lane')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if present {
            // Its index statements still run (they are safe to run again):
            // every claim names the lane index.
            conn.execute_batch(
                "DROP INDEX IF EXISTS deliveries_live_head;
                 CREATE INDEX IF NOT EXISTS deliveries_live_head_lane ON deliveries(channel_id,lane,seq) WHERE state IN ('pending','retrying','in_flight');",
            )
            .map_err(error)?;
        } else {
            conn.execute_batch(include_str!("../migrations/0043_delivery_lanes.sql"))
                .map_err(error)?;
        }
        conn.pragma_update(None, "user_version", DELIVERY_LANES_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < WIKI_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0044_wiki.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", WIKI_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < CLIENT_SESSION_SCHEMA_VERSION {
        let present: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='client_session')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !present {
            conn.execute_batch(include_str!("../migrations/0045_client_session.sql"))
                .map_err(error)?;
        }
        conn.pragma_update(None, "user_version", CLIENT_SESSION_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < ITEM_WAITS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0046_item_waits.sql"))
            .map_err(error)?;
        crate::waits::backfill_item_waits(conn)?;
        conn.pragma_update(None, "user_version", ITEM_WAITS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < FAVORITES_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0047_favorites.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", FAVORITES_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < EVENTS_ACTOR_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0048_events_actor.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", EVENTS_ACTOR_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < EVENT_SCOPE_BOARDS_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0049_event_scope_boards.sql"))
            .map_err(error)?;
        crate::event_scope::backfill(conn)?;
        conn.pragma_update(None, "user_version", EVENT_SCOPE_BOARDS_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < BOARD_APPEARANCE_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0050_board_appearance.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", BOARD_APPEARANCE_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < PROJECT_MILESTONES_SCHEMA_VERSION {
        let sql = "SELECT (SELECT COUNT(*) FROM pragma_table_info('items') WHERE name='milestone_id') \
            + (SELECT COUNT(*) FROM sqlite_master WHERE (type='table' AND name='project_milestones') \
            OR (type='index' AND name IN ('project_milestones_order','items_milestone','items_project_milestone_status')) \
            OR (type='trigger' AND name IN ('items_milestone_guard_insert','items_milestone_guard_update','project_milestones_project_insert','project_milestones_project_update')))";
        let found: i64 = conn.query_row(sql, [], |r| r.get(0)).map_err(error)?;
        if found == 0 {
            conn.execute_batch(include_str!("../migrations/0051_project_milestones.sql"))
                .map_err(error)?;
        } else if found != 9 {
            return Err(StoreError::Unavailable(
                "incomplete schema 51: repair or restore a backup".into(),
            ));
        }
        conn.pragma_update(None, "user_version", PROJECT_MILESTONES_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < PROJECT_APPEARANCE_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0052_project_appearance.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", PROJECT_APPEARANCE_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < OWNER_ASSIGNMENT_SCHEMA_VERSION {
        // Older upgrade fixtures can already have the column.
        let sql = "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='owner_assigned_at')";
        let present: bool = conn.query_row(sql, [], |row| row.get(0)).map_err(error)?;
        if !present {
            conn.execute_batch(include_str!("../migrations/0053_owner_assignment.sql"))
                .map_err(error)?;
        }
        conn.pragma_update(None, "user_version", OWNER_ASSIGNMENT_SCHEMA_VERSION)
            .map_err(error)?;
    }
    if from < BOARD_ORDER_SCHEMA_VERSION {
        conn.execute_batch(include_str!("../migrations/0054_board_order.sql"))
            .map_err(error)?;
        conn.pragma_update(None, "user_version", BOARD_ORDER_SCHEMA_VERSION)
            .map_err(error)?;
    }
    Ok(())
}

/// Backfills event-time project affiliation in item/sequence order. Cardless
/// events inherit the nearest earlier event for that item; card-bearing events
/// and deletion tombstones record any observed project transition. The migration
/// never consults the current `items.project_id`, which may describe a later move
/// or deletion.
fn backfill_event_projects(conn: &Connection) -> Result<()> {
    let mut statement = conn
        .prepare(
            "SELECT seq,item_id,kind,data FROM events WHERE item_id IS NOT NULL ORDER BY item_id,seq",
        )
        .map_err(error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(error)?;
    let mut events = Vec::new();
    for row in rows {
        events.push(row.map_err(error)?);
    }
    drop(statement);

    let mut previous_item = String::new();
    let mut previous_project = None;
    let mut has_previous = false;
    for (seq, item, kind, data) in events {
        if item != previous_item {
            previous_item.clone_from(&item);
            previous_project = None;
            has_previous = false;
        }
        let data: serde_json::Value = serde_json::from_str(&data).map_err(json_error)?;
        let observed = if kind == "item_deleted" {
            Some(
                data.get("project_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned),
            )
        } else {
            data.get("item")
                .and_then(serde_json::Value::as_object)
                .map(|card| {
                    card.get("project_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
        };
        let project = observed.clone().unwrap_or_else(|| previous_project.clone());
        let from_project = if has_previous && observed.is_some() && project != previous_project {
            previous_project.clone()
        } else {
            None
        };
        conn.execute(
            "UPDATE events SET project_id=?,from_project_id=? WHERE seq=?",
            params![project, from_project, seq],
        )
        .map_err(error)?;
        previous_project = project;
        has_previous = true;
    }
    Ok(())
}

pub(crate) fn store_id(conn: &Connection) -> Result<StoreId> {
    let id: String = conn
        .query_row("SELECT value FROM meta WHERE key='store_id'", [], |r| {
            r.get(0)
        })
        .map_err(error)?;
    id.parse().map_err(invalid)
}
pub(crate) fn head(conn: &Connection, store_id: StoreId) -> Result<Cursor> {
    conn.query_row(
        "SELECT seq,tag FROM events ORDER BY seq DESC LIMIT 1",
        [],
        |r| {
            Ok(Cursor {
                store_id,
                seq: Seq(unsigned(r, 0)?),
                tag: EventTag(r.get(1)?),
            })
        },
    )
    .optional()
    .map_err(error)
    .map(|v| v.unwrap_or_else(|| Cursor::start(store_id)))
}
pub(crate) fn check_cursor(conn: &Connection, store_id: StoreId, cursor: &Cursor) -> Result<()> {
    if cursor.store_id != store_id {
        return Err(StoreError::SnapshotRequired);
    }
    if cursor.seq == Seq::ZERO {
        return Ok(());
    }
    let tag: Option<u32> = conn
        .query_row(
            "SELECT tag FROM events WHERE seq=?",
            [i64::try_from(cursor.seq.0).map_err(|_| StoreError::SnapshotRequired)?],
            |r| r.get(0),
        )
        .optional()
        .map_err(error)?;
    if tag == Some(cursor.tag.0) {
        Ok(())
    } else {
        Err(StoreError::SnapshotRequired)
    }
}
pub(crate) fn one<T: DeserializeOwned>(
    conn: &Connection,
    table: &str,
    id: impl ToString + Copy,
    what: &'static str,
) -> Result<T> {
    let value: Option<String> = conn
        .query_row(
            &format!("SELECT data FROM {table} WHERE id=?"),
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .map_err(error)?;
    decode(&value.ok_or(StoreError::NotFound { what })?)
}
pub(crate) fn rows<T: DeserializeOwned>(
    conn: &Connection,
    sql: &str,
    values: Vec<Value>,
) -> Result<Vec<T>> {
    let mut statement = conn.prepare(sql).map_err(error)?;
    let values = statement
        .query_map(rusqlite::params_from_iter(values), |r| {
            r.get::<_, String>(0)
        })
        .map_err(error)?;
    values.map(|v| decode(&v.map_err(error)?)).collect()
}
pub(crate) fn statuses(conn: &Connection, board: BoardId, kind: ItemKind) -> Result<Vec<Status>> {
    if kind == ItemKind::Unknown {
        return Err(StoreError::Invalid("unknown item kind".into()));
    }
    let _: Board = one(conn, "boards", board, "board")?;
    rows(
        conn,
        "SELECT data FROM statuses WHERE board_id=? AND kind=? ORDER BY position,id",
        vec![board.to_string().into(), enum_text(&kind)?.into()],
    )
}
pub(crate) fn board_aliases(conn: &Connection, board: BoardId) -> Result<Vec<BoardSlug>> {
    rows(
        conn,
        "SELECT json_quote(slug) FROM board_aliases WHERE board_id=? ORDER BY slug COLLATE NOCASE, slug COLLATE BINARY",
        vec![board.to_string().into()],
    )
}
pub(crate) fn save_board(conn: &Connection, p: &Board) -> Result<()> {
    let reserved: Option<String> = conn
        .query_row(
            "SELECT board_id FROM board_aliases WHERE slug=? AND board_id<>?",
            params![p.slug.as_str(), p.id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(error)?;
    if let Some(board) = reserved {
        return Err(StoreError::Conflict(ConflictReason::SlugReserved {
            board: board.parse().map_err(invalid)?,
        }));
    }
    // `viewer_role` is per-viewer read metadata and must never be persisted
    // inside `boards.data`.
    let encoded = if p.viewer_role.is_some() {
        let mut stored = p.clone();
        stored.viewer_role = None;
        encode(&stored)?
    } else {
        encode(p)?
    };
    conn.execute("INSERT INTO boards(id,slug,name,description,instructions,instructions_version,version,created_by,created_at,updated_at,data) VALUES(?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET slug=excluded.slug,name=excluded.name,description=excluded.description,instructions=excluded.instructions,instructions_version=excluded.instructions_version,version=excluded.version,updated_at=excluded.updated_at,data=excluded.data", params![p.id.to_string(),p.slug.as_str(),p.name,p.description,p.instructions.as_str(),integer(p.instructions_version)?,integer(p.version)?,p.created_by.id.to_string(),p.created_at.0,p.updated_at.0,encoded]).map_err(|e| if raised_slug_reserved(&e) {slug_reserved(conn, p.slug.as_str(), p.id, e)} else if e.sqlite_error_code()==Some(rusqlite::ErrorCode::ConstraintViolation) {StoreError::Conflict(ConflictReason::SlugTaken)} else {error(e)})?;
    Ok(())
}
/// Records `slug` as a former slug of `board`. Another board holding it, as
/// its current slug (the `0026` trigger) or as an alias (the primary key),
/// is `conflict/slug_reserved` naming that board.
pub(crate) fn insert_board_alias(
    conn: &Connection,
    slug: &BoardSlug,
    board: BoardId,
) -> Result<()> {
    conn.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES(?,?)",
        params![slug.as_str(), board.to_string()],
    )
    .map_err(|e| {
        let taken = matches!(
            &e,
            rusqlite::Error::SqliteFailure(failure, _)
                if matches!(
                    failure.extended_code,
                    rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
                        | rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                )
        );
        if taken || raised_slug_reserved(&e) {
            slug_reserved(conn, slug.as_str(), board, e)
        } else {
            error(e)
        }
    })?;
    Ok(())
}
/// Whether `error` is the abort the `0026` triggers raise.
fn raised_slug_reserved(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, Some(message))
            if failure.code == rusqlite::ErrorCode::ConstraintViolation
                && message == SLUG_RESERVED_ABORT
    )
}
/// Names the board other than `board` that holds `slug`, as an alias or as
/// its current slug, re-read in the same transaction as the refused write.
/// The original error stands when no such board is found.
fn slug_reserved(
    conn: &Connection,
    slug: &str,
    board: BoardId,
    cause: rusqlite::Error,
) -> StoreError {
    let holder: rusqlite::Result<Option<String>> = conn.query_row(
        "SELECT COALESCE(
            (SELECT board_id FROM board_aliases WHERE slug=?1 AND board_id<>?2),
            (SELECT id FROM boards WHERE slug=?1 AND id<>?2))",
        params![slug, board.to_string()],
        |row| row.get(0),
    );
    match holder {
        Ok(Some(holder)) => match holder.parse() {
            Ok(holder) => StoreError::Conflict(ConflictReason::SlugReserved { board: holder }),
            Err(e) => invalid(e),
        },
        Ok(None) => error(cause),
        Err(e) => error(e),
    }
}
/// Whether `error` is the abort the `0028` item key alias triggers raise.
pub(crate) fn raised_item_key_exists(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, Some(message))
            if failure.code == rusqlite::ErrorCode::ConstraintViolation
                && message == ITEM_KEY_EXISTS_ABORT
    )
}
/// Names the item that reserves `key` on `board`, re-read in the same
/// transaction as the refused write. The original error stands if it is gone.
pub(crate) fn item_key_alias_conflict(
    conn: &Connection,
    board: BoardId,
    key: &ItemKey,
    item: ItemId,
    cause: rusqlite::Error,
) -> StoreError {
    let holder: rusqlite::Result<Option<String>> = conn.query_row(
        "SELECT COALESCE(
            (SELECT item_id FROM item_key_aliases WHERE board_id=?1 AND key=?2 AND item_id<>?3),
            (SELECT id FROM items WHERE board_id=?1 AND key=?2 AND id<>?3))",
        params![board.to_string(), key.as_str(), item.to_string()],
        |row| row.get(0),
    );
    match holder {
        Ok(Some(holder)) => match holder.parse() {
            Ok(item) => StoreError::Conflict(ConflictReason::KeyExists { item }),
            Err(error) => invalid(error),
        },
        Ok(None) => error(cause),
        Err(cause) => error(cause),
    }
}
pub(crate) fn save_status(conn: &Connection, s: &Status) -> Result<()> {
    conn.execute("INSERT INTO statuses(id,board_id,kind,name,category,position,color,role,data) VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,category=excluded.category,position=excluded.position,color=excluded.color,role=excluded.role,data=excluded.data",params![s.id.to_string(),s.board_id.to_string(),enum_text(&s.kind)?,s.name.as_str(),s.category.as_str(),s.position,s.color.as_ref().map(Color::as_str),s.role.map(|role| enum_text(&role)).transpose()?,encode(s)?]).map_err(|e| if e.sqlite_error_code()==Some(rusqlite::ErrorCode::ConstraintViolation) {StoreError::Conflict(ConflictReason::NameTaken)} else {error(e)})?;
    Ok(())
}
pub(crate) fn save_item(
    conn: &Connection,
    t: &ItemDetail,
    fingerprint: Option<&Fingerprint>,
) -> Result<()> {
    let c = &t.card;
    board_core::field::validate_fields(&c.fields).map_err(invalid)?;
    let mut stored_card = c.clone();
    stored_card.status_category = None;
    stored_card.milestone = None;
    let card_data = encode(&stored_card)?;
    let mut stored_detail = t.clone();
    stored_detail.card.status_category = None;
    stored_detail.card.milestone = None;
    // Occurrences live in `mentions`; every read fills them from there.
    stored_detail.mentions.clear();
    stored_detail.dependencies.clear();
    stored_detail.dependents.clear();
    stored_detail.relations = board_core::ItemRelations::default();
    stored_detail.active_waits.clear();
    let detail_data = encode(&stored_detail)?;
    let prior_subscribers = item_subscribers(conn, c.id)?;
    let prior_levels = prior_subscribers
        .iter()
        .map(|subscription| (subscription.agent.id, subscription.level))
        .collect::<std::collections::BTreeMap<_, _>>();
    let desired_ids = c
        .subscriber_ids
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    conn.execute("INSERT INTO items(id,board_id,kind,status_id,number,key,key_fingerprint,title,description,owner,waiting_on,waiting_by,waiting_question,waiting_since,priority,estimate,due,rank,project_id,parent_id,version,comment_count,attachment_count,child_count,open_child_count,open_deps,dep_count,task_count,open_task_count,created_by,created_by_name,created_at,updated_at,status_changed_at,claimed_at,owner_active_at,completed_at,card,data,owner_assigned_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET status_id=excluded.status_id,title=excluded.title,description=excluded.description,owner=excluded.owner,waiting_on=excluded.waiting_on,waiting_by=excluded.waiting_by,waiting_question=excluded.waiting_question,waiting_since=excluded.waiting_since,priority=excluded.priority,estimate=excluded.estimate,due=excluded.due,rank=excluded.rank,project_id=excluded.project_id,parent_id=excluded.parent_id,version=excluded.version,comment_count=excluded.comment_count,attachment_count=excluded.attachment_count,child_count=excluded.child_count,open_child_count=excluded.open_child_count,open_deps=excluded.open_deps,dep_count=excluded.dep_count,task_count=excluded.task_count,open_task_count=excluded.open_task_count,updated_at=excluded.updated_at,status_changed_at=excluded.status_changed_at,claimed_at=excluded.claimed_at,owner_active_at=excluded.owner_active_at,completed_at=excluded.completed_at,card=excluded.card,data=excluded.data,owner_assigned_at=excluded.owner_assigned_at",params![c.id.to_string(),c.board_id.to_string(),enum_text(&c.kind)?,c.status_id.to_string(),integer(c.number)?,c.key.as_ref().map(ItemKey::as_str),fingerprint.map(ToString::to_string),c.title.as_str(),t.description.as_str(),c.owner.as_ref().map(|o|o.id.to_string()),c.waiting_on.as_ref().map(|agent|agent.id.to_string()),c.waiting_by.as_ref().map(|agent|agent.id.to_string()),c.waiting_question.as_deref(),c.waiting_since.map(|at|at.0),c.priority.level(),c.estimate.map(board_core::Estimate::points),c.due.map(|due|due.to_string()),c.rank.as_str(),c.project_id.map(|v|v.to_string()),c.parent_id.map(|v|v.to_string()),integer(c.version)?,integer(c.comment_count)?,integer(c.attachment_count)?,c.child_count.map(integer).transpose()?,c.open_child_count.map(integer).transpose()?,integer(c.open_deps.unwrap_or(0))?,integer(c.dep_count.unwrap_or(0))?,c.task_count.map(integer).transpose()?,c.open_task_count.map(integer).transpose()?,c.created_by.id.to_string(),c.created_by.name.as_str(),c.created_at.0,c.updated_at.0,c.status_changed_at.0,c.claimed_at.map(|v|v.0),c.owner_liveness_at().map(|v|v.0),c.completed_at.map(|v|v.0),card_data,detail_data,c.owner_assigned_at.map(|v|v.0)]).map_err(|cause| {
        if raised_item_key_exists(&cause) {
            if let Some(key) = c.key.as_ref() {
                item_key_alias_conflict(conn, c.board_id, key, c.id, cause)
            } else {
                error(cause)
            }
        } else {
            error(cause)
        }
    })?;
    conn.execute(
        "DELETE FROM item_labels WHERE item_id=?",
        [c.id.to_string()],
    )
    .map_err(error)?;
    for label in &c.labels {
        conn.execute(
            "INSERT INTO item_labels(item_id,label_id) VALUES(?,?)",
            params![c.id.to_string(), label.to_string()],
        )
        .map_err(error)?;
    }
    conn.execute(
        "DELETE FROM item_pull_requests WHERE item=?",
        [c.id.to_string()],
    )
    .map_err(error)?;
    for reference in &c.pull_requests {
        conn.execute(
            "INSERT INTO item_pull_requests(item,owner,repo,number) VALUES(?,?,?,?)",
            params![
                c.id.to_string(),
                reference.owner(),
                reference.repo(),
                reference.number()
            ],
        )
        .map_err(error)?;
    }
    for subscription in &prior_subscribers {
        if !desired_ids.contains(&subscription.agent.id) {
            conn.execute(
                "DELETE FROM item_subscribers WHERE item=? AND agent=?",
                params![c.id.to_string(), subscription.agent.id.to_string()],
            )
            .map_err(error)?;
        }
    }
    for agent in &c.subscriber_ids {
        let level = t
            .subscribers
            .iter()
            .find(|subscription| subscription.agent.id == *agent)
            .map(|subscription| subscription.level)
            .or_else(|| prior_levels.get(agent).copied())
            .unwrap_or_default();
        match prior_levels.get(agent) {
            Some(previous) if *previous == level => {}
            Some(_) => {
                conn.execute(
                    "UPDATE item_subscribers SET level=? WHERE item=? AND agent=?",
                    params![enum_text(&level)?, c.id.to_string(), agent.to_string()],
                )
                .map_err(error)?;
            }
            None => {
                conn.execute(
                    "INSERT INTO item_subscribers(item,agent,level) VALUES(?,?,?)",
                    params![c.id.to_string(), agent.to_string(), enum_text(&level)?],
                )
                .map_err(error)?;
            }
        }
    }
    conn.execute("DELETE FROM item_links WHERE item_id=?", [c.id.to_string()])
        .map_err(error)?;
    for (index, link) in t.links.iter().enumerate() {
        conn.execute(
            "INSERT INTO item_links(item_id,position,data,kind,target) VALUES(?,?,?,?,?)",
            params![
                c.id.to_string(),
                i64::try_from(index).map_err(invalid)?,
                encode(link)?,
                link.kind.as_str(),
                link.target.as_str(),
            ],
        )
        .map_err(error)?;
    }
    conn.execute("DELETE FROM item_fields WHERE item=?", [c.id.to_string()])
        .map_err(error)?;
    for (key, value) in &c.fields {
        conn.execute(
            "INSERT INTO item_fields(item,key,value) VALUES(?,?,?)",
            params![c.id.to_string(), key.as_str(), value.as_str()],
        )
        .map_err(error)?;
    }
    Ok(())
}

pub(crate) fn project_status_category(conn: &Connection, card: &mut ItemCard) -> Result<()> {
    let category: String = conn
        .query_row(
            "SELECT category FROM statuses WHERE id=?",
            [card.status_id.to_string()],
            |row| row.get(0),
        )
        .map_err(error)?;
    card.status_category =
        Some(serde_json::from_value(serde_json::Value::String(category)).map_err(json_error)?);
    crate::milestones::project_milestones(conn, [card])?;
    Ok(())
}

pub(crate) fn project_item_detail(conn: &Connection, detail: &mut ItemDetail) -> Result<()> {
    project_status_category(conn, &mut detail.card)
}

pub(crate) fn cards(conn: &Connection, sql: &str, values: Vec<Value>) -> Result<Vec<ItemCard>> {
    let mut out = raw_cards(conn, sql, values)?;
    crate::milestones::project_milestones(conn, &mut out)?;
    Ok(out)
}
fn raw_cards(conn: &Connection, sql: &str, values: Vec<Value>) -> Result<Vec<ItemCard>> {
    let mut statement = conn.prepare(sql).map_err(error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(error)?;
    rows.map(|row| {
        let (data, category) = row.map_err(error)?;
        let mut card: ItemCard = decode(&data)?;
        card.status_category =
            Some(serde_json::from_value(serde_json::Value::String(category)).map_err(json_error)?);
        Ok(card)
    })
    .collect()
}
pub(crate) fn item_subscribers(conn: &Connection, item: ItemId) -> Result<Vec<SubscriptionRef>> {
    let mut statement = conn
        .prepare(
            "SELECT a.data,s.level FROM item_subscribers s
             JOIN agents a ON a.id=s.agent WHERE s.item=? ORDER BY s.agent",
        )
        .map_err(error)?;
    let rows = statement
        .query_map([item.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(error)?;
    rows.map(|row| {
        let (agent_data, level) = row.map_err(error)?;
        let agent: Agent = decode(&agent_data)?;
        let level = serde_json::from_value(serde_json::Value::String(level)).map_err(json_error)?;
        Ok(SubscriptionRef {
            agent: AgentRef::from(&agent),
            level,
        })
    })
    .collect()
}

pub(crate) fn mention_occurrences_for_source(
    conn: &Connection,
    item: ItemId,
    source_kind: &str,
    source_id: &str,
) -> Result<Vec<MentionOccurrence>> {
    let mut statement = conn
        .prepare(
            "SELECT a.data,m.start,m.len FROM mentions m JOIN agents a ON a.id=m.agent \
             WHERE m.item=? AND m.source_kind=? AND m.source_id=? ORDER BY m.start",
        )
        .map_err(error)?;
    let rows = statement
        .query_map(params![item.to_string(), source_kind, source_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(error)?;
    rows.map(|row| {
        let (data, start, len) = row.map_err(error)?;
        let agent: Agent = decode(&data)?;
        Ok(MentionOccurrence {
            agent: AgentRef::from(&agent),
            start: usize::try_from(start).map_err(invalid)?,
            len: usize::try_from(len).map_err(invalid)?,
        })
    })
    .collect()
}

pub(crate) fn item_mentions(conn: &Connection, item: ItemId) -> Result<Vec<ItemMention>> {
    let mut statement = conn
        .prepare(
            "SELECT m.source_kind,a.data,m.start,m.len FROM mentions m \
             JOIN agents a ON a.id=m.agent WHERE m.item=? AND m.source_kind IN ('title','description') \
             ORDER BY CASE m.source_kind WHEN 'title' THEN 0 ELSE 1 END,m.start",
        )
        .map_err(error)?;
    let rows = statement
        .query_map([item.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(error)?;
    rows.map(|row| {
        let (source, agent_data, start, len) = row.map_err(error)?;
        let source = match source.as_str() {
            "title" => MentionSource::Title,
            "description" => MentionSource::Description,
            _ => return Err(StoreError::Internal("invalid item mention source".into())),
        };
        let agent: Agent = decode(&agent_data)?;
        Ok(ItemMention {
            source,
            agent: AgentRef::from(&agent),
            start: usize::try_from(start).map_err(invalid)?,
            len: usize::try_from(len).map_err(invalid)?,
        })
    })
    .collect()
}

pub(crate) fn subscriber_levels(
    conn: &Connection,
    item: ItemId,
) -> Result<Vec<(AgentId, SubscriptionLevel)>> {
    Ok(item_subscribers(conn, item)?
        .into_iter()
        .map(|subscription| (subscription.agent.id, subscription.level))
        .collect())
}
pub(crate) fn active_agent(conn: &Connection, id: AgentId) -> Result<AgentRef> {
    let agent: Agent = one(conn, "agents", id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Err(StoreError::Invalid(
            "owners, subscribers and waited-on agents must be active".into(),
        ));
    }
    Ok(AgentRef::from(&agent))
}

/// Like [`active_agent`], but also refuses an agent whose `expires_at` has
/// passed at `now` before the expiry sweep has disabled it.
pub(crate) fn active_agent_at(conn: &Connection, id: AgentId, now: Timestamp) -> Result<AgentRef> {
    let agent: Agent = one(conn, "agents", id, "agent")?;
    if agent.state != board_core::AgentState::Active
        || agent.expires_at.is_some_and(|expires| expires <= now)
    {
        return Err(StoreError::Invalid(
            "owners, subscribers and waited-on agents must be active".into(),
        ));
    }
    Ok(AgentRef::from(&agent))
}
pub(crate) fn member(conn: &Connection, ctx: &WriteCtx, board: BoardId) -> Result<()> {
    let _: Board = one(conn, "boards", board, "board")?;
    let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    require_board_member(conn, board, agent)
}

pub(crate) fn require_board_member(
    conn: &Connection,
    board: BoardId,
    agent: AgentId,
) -> Result<()> {
    if is_board_member(conn, board, agent)? {
        Ok(())
    } else {
        Err(StoreError::Conflict(ConflictReason::NotAMember { board }))
    }
}

pub(crate) fn is_board_member(conn: &Connection, board: BoardId, agent: AgentId) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=?)",
        params![board.to_string(), agent.to_string()],
        |row| row.get(0),
    )
    .map_err(error)
}

/// A board's estimate scale, read in the caller's transaction. The
/// setting lives in the board's JSON data; a board from before it reads as
/// `off`, and a name from a newer version as `Unknown` (also off).
pub(crate) fn estimate_scale(
    conn: &Connection,
    board: BoardId,
) -> Result<board_core::EstimateScale> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT json_extract(data,'$.estimate_scale') FROM boards WHERE id=?",
            params![board.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(error)?
        .flatten();
    Ok(raw.map_or(board_core::EstimateScale::Off, |name| {
        board_core::EstimateScale::parse(&name).unwrap_or(board_core::EstimateScale::Unknown)
    }))
}

/// Refuses an estimate the board's scale does not accept. The
/// write transaction reads the scale, so a concurrent scale change cannot
/// let a value through that the committed scale refuses.
pub(crate) fn check_estimate(
    conn: &Connection,
    board: BoardId,
    estimate: board_core::Estimate,
) -> Result<()> {
    let scale = estimate_scale(conn, board)?;
    if scale.accepts(estimate) {
        return Ok(());
    }
    let reason = if scale.is_on() {
        let points: Vec<String> = scale.points().iter().map(u8::to_string).collect();
        format!(
            "must be one of {} on the board's {} scale",
            points.join(", "),
            scale.as_str()
        )
    } else {
        "estimates are off on this board".to_owned()
    };
    Err(invalid(board_core::CoreError::invalid("estimate", reason)))
}

pub(crate) fn require_admin(conn: &Connection, ctx: &WriteCtx, board: BoardId) -> Result<()> {
    let _: Board = one(conn, "boards", board, "board")?;
    if ctx.actor.is_local_admin() {
        return Ok(());
    }
    let agent = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
    require_board_admin(conn, board, agent)
}

pub(crate) fn require_board_admin(conn: &Connection, board: BoardId, agent: AgentId) -> Result<()> {
    require_board_member(conn, board, agent)?;
    if is_board_admin(conn, board, agent)? {
        Ok(())
    } else {
        Err(StoreError::Forbidden(
            board_store::ForbiddenReason::AdminRequired { board },
        ))
    }
}
fn is_board_admin(conn: &Connection, board: BoardId, agent: AgentId) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM board_members WHERE board_id=? AND agent_id=? AND role='admin')",
        params![board.to_string(), agent.to_string()],
        |row| row.get(0),
    )
    .map_err(error)
}
pub(crate) fn save_label(conn: &Connection, l: &Label) -> Result<()> {
    conn.execute("INSERT INTO labels(id,board_id,name,name_fold,color,description,group_id,applies_to,version,created_by,created_at,updated_at,data) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name,name_fold=excluded.name_fold,color=excluded.color,description=excluded.description,group_id=excluded.group_id,applies_to=excluded.applies_to,version=excluded.version,updated_at=excluded.updated_at,data=excluded.data",params![l.id.to_string(),l.board_id.to_string(),l.name.as_str(),l.name.fold(),l.color.as_ref().map(Color::as_str),l.description,l.group.map(|g|g.to_string()),enum_text(&l.applies_to)?,integer(l.version)?,l.created_by.id.to_string(),l.created_at.0,l.updated_at.0,encode(l)?]).map_err(|e|if e.sqlite_error_code()==Some(rusqlite::ErrorCode::ConstraintViolation){StoreError::Conflict(ConflictReason::NameTaken)}else{error(e)})?;
    Ok(())
}
/// Runs on the writer connection under the job savepoint. The same transaction
/// observes credential revocation and applies the mutation, so a request cannot
/// outlive the authority of the token it originally authenticated with.
pub(crate) fn authorize_write(conn: &Connection, ctx: &WriteCtx, now: Timestamp) -> Result<()> {
    authorize_actor(conn, &ctx.actor, now)?;
    if ctx
        .idempotency
        .as_ref()
        .is_some_and(|key| crate::wiki::is_write_method(&key.method))
    {
        return Err(StoreError::Invalid(
            "wiki idempotency requires a wiki write".into(),
        ));
    }
    Ok(())
}

pub(crate) fn authorize_actor(
    conn: &Connection,
    actor: &board_core::ActorRef,
    now: Timestamp,
) -> Result<()> {
    let board_core::ActorRef::Agent {
        agent,
        token_digest,
    } = actor
    else {
        return Ok(());
    };
    // The digest comparison is SQLite equality, not a Rust byte comparison.
    let valid: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agents WHERE id=? AND state='active' AND token_sha256=? AND (expires_at IS NULL OR expires_at>?))",
            params![agent.id.to_string(), token_digest.as_bytes().as_slice(), now.0],
            |row| row.get(0),
        )
        .map_err(error)?;
    if valid {
        Ok(())
    } else {
        Err(StoreError::Unauthorized)
    }
}

/// Plain replay accepts local results. A hosted ledger requires scoped
/// replay for its retention period, including after hosted mode is disabled.
/// An `answer_wait` replay also checks the stored text.
pub(crate) fn decode_replayed_result(method: &str, raw: &str) -> Result<serde_json::Value> {
    let value = decode(raw)?;
    if crate::hosted::is_ledger(&value) {
        return Err(StoreError::Internal(
            "stored result needs the hosted scope".into(),
        ));
    }
    check_replayed_result(method, value)
}

pub(crate) fn check_replayed_result(
    method: &str,
    value: serde_json::Value,
) -> Result<serde_json::Value> {
    if method == "answer_wait" {
        let answered: board_store::WaitAnswered =
            serde_json::from_value(value.clone()).map_err(json_error)?;
        if crate::operations::replayed_answer_is_refused(&answered) {
            return Err(StoreError::Invalid(
                crate::operations::WAIT_TEXT_REFUSED.into(),
            ));
        }
    }
    Ok(value)
}

pub(crate) fn replay(conn: &Connection, ctx: &WriteCtx) -> Result<Option<Outcome>> {
    let Some(idem) = &ctx.idempotency else {
        return Ok(None);
    };
    if ctx.actor.is_local_admin() {
        return Err(StoreError::Invalid(
            "local administration cannot use idempotency".into(),
        ));
    }
    let row = conn
        .query_row(
            "SELECT method,fingerprint,result,cursor,inbox_cursor FROM idempotency WHERE agent=? AND key=? AND created_at>=?",
            params![
                ctx.actor
                    .id()
                    .ok_or_else(|| StoreError::Invalid(
                        "local admin cannot use idempotency".into()
                    ))?
                    .to_string(),
                idem.key.as_str(),
                ctx.now
                    .0
                    .saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(error)?;
    let Some((method, fingerprint, result, cursor, inbox_cursor)) = row else {
        return Ok(None);
    };
    if method != idem.method || fingerprint != idem.fingerprint.to_string() {
        return Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused));
    }
    Ok(Some(Outcome {
        erasure: None,
        value: decode_replayed_result(&method, &result)?,
        events: vec![],
        inbox_events: vec![],
        cursor: cursor.parse().map_err(invalid)?,
        inbox_cursor: inbox_cursor
            .map(|cursor| cursor.parse().map_err(invalid))
            .transpose()?,
        replayed: true,
        checkpoint: false,
        truncate_wal: false,
        truncate_wal_deferred: false,
        revoked_agents: Vec::new(),
        deleted_board_grants: Vec::new(),
        generation: 0,
    }))
}
pub(crate) fn remember(
    conn: &Connection,
    ctx: &WriteCtx,
    result: &Outcome,
    ledger: &serde_json::Value,
) -> Result<bool> {
    let mut removed = false;
    if let Some(idem) = &ctx.idempotency {
        let agent = ctx
            .actor
            .id()
            .ok_or_else(|| StoreError::Invalid("local admin cannot use idempotency".into()))?
            .to_string();
        // Remove an expired row for the same (agent, key) pair before
        // inserting so the UNIQUE constraint does not reject a reuse that
        // falls after the retention window.
        let expired = conn
            .execute(
                "DELETE FROM idempotency WHERE agent=? AND key=? AND created_at<?",
                params![
                    &agent,
                    idem.key.as_str(),
                    ctx.now
                        .0
                        .saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)
                ],
            )
            .map_err(error)?;
        removed = expired > 0;
        conn.execute("INSERT INTO idempotency(agent,key,method,fingerprint,result,cursor,created_at,inbox_cursor) VALUES(?,?,?,?,?,?,?,?)",params![agent,idem.key.as_str(),idem.method,idem.fingerprint.to_string(),encode(ledger)?,result.cursor.to_string(),ctx.now.0,result.inbox_cursor.map(|c|c.to_string())]).map_err(error)?;
    }
    Ok(removed)
}

pub(crate) struct Mutation<'a> {
    pub(crate) conn: &'a Connection,
    pub(crate) ctx: &'a WriteCtx,
    pub(crate) admin_grants_only: bool,
    pub(crate) replay_admin_boards: Vec<BoardId>,
    /// Writer-side timestamp computed when the job starts (`max(ctx.now, clock)`).
    pub(crate) now_at_write: Timestamp,
    pub(crate) events: Vec<Arc<Event>>,
    pub(crate) inbox_events: Vec<Arc<board_core::InboxEvent>>,
    pub(crate) mention_notices: Vec<board_core::MentionNotice>,
    pub(crate) replayed: bool,
    /// Set by a write that removed text (a comment, item or board delete or
    /// a revision purge): the write records the vacuum marker in its
    /// transaction, and the writer truncates the WAL after the commit and
    /// compacts the store later.
    pub(crate) checkpoint: bool,
    /// Set when the write removes stored content and needs a WAL truncate.
    pub(crate) truncate_wal: bool,
    pub(crate) truncate_wal_deferred: bool,
    pub(crate) revoked_agents: Vec<AgentId>,
    pub(crate) deleted_board_grants: Vec<(AgentId, BoardId)>,
    /// Boards of the blockers each dependent had earlier in this write.
    pub(crate) blocker_boards: BTreeMap<TaskId, BTreeSet<BoardId>>,
}

#[derive(Clone, Copy)]
enum EventProject {
    FromItem,
    Explicit(Option<ProjectId>),
}

#[derive(Clone, Copy, Default)]
pub(crate) struct NotificationSuppression<'a> {
    pub(crate) recipients: &'a [AgentId],
    pub(crate) mentions: &'a [AgentId],
}

/// Boards that hold the blockers of a task, read from the dependency table.
pub(crate) fn blocker_boards(conn: &Connection, task: TaskId) -> Result<BTreeSet<BoardId>> {
    let mut statement = conn
        .prepare(
            "SELECT DISTINCT i.board_id FROM task_deps d JOIN items i ON i.id=d.depends_on WHERE d.task=?",
        )
        .map_err(error)?;
    let rows = statement
        .query_map([task.to_string()], |row| row.get::<_, String>(0))
        .map_err(error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(error)?;
    rows.iter()
        .map(|board| board.parse().map_err(invalid))
        .collect()
}

impl Mutation<'_> {
    /// Adds the boards of the task's current blockers to the write's record.
    pub(crate) fn remember_blocker_boards(&mut self, task: TaskId) -> Result<()> {
        if self.admin_grants_only {
            let boards = blocker_boards(self.conn, task)?;
            self.blocker_boards.entry(task).or_default().extend(boards);
        }
        Ok(())
    }

    /// Adds the blocker boards of every task that depends on the blocker.
    pub(crate) fn remember_dependent_boards(&mut self, blocker: TaskId) -> Result<()> {
        if !self.admin_grants_only {
            return Ok(());
        }
        let mut statement = self
            .conn
            .prepare("SELECT task FROM task_deps INDEXED BY task_deps_reverse WHERE depends_on=?")
            .map_err(error)?;
        let dependents = statement
            .query_map([blocker.to_string()], |row| row.get::<_, String>(0))
            .map_err(error)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(error)?;
        drop(statement);
        for dependent in dependents {
            self.remember_blocker_boards(dependent.parse().map_err(invalid)?)?;
        }
        Ok(())
    }

    fn record_admin_board(&mut self, board: BoardId) {
        if self.admin_grants_only && !self.replay_admin_boards.contains(&board) {
            self.replay_admin_boards.push(board);
        }
    }
    pub(crate) fn require_admin(&mut self, board: BoardId) -> Result<()> {
        require_admin(self.conn, self.ctx, board)?;
        self.record_admin_board(board);
        Ok(())
    }
    pub(crate) fn uses_board_admin(&mut self, board: BoardId) -> Result<bool> {
        let Some(agent) = self.ctx.actor.id() else {
            return Ok(false);
        };
        let admin = is_board_admin(self.conn, board, agent)?;
        if admin {
            self.record_admin_board(board);
        }
        Ok(admin)
    }
    pub(crate) fn emit(
        &mut self,
        board: impl Into<Option<BoardId>>,
        item: Option<ItemId>,
        body: EventBody,
    ) -> Result<()> {
        self.emit_inner(
            board,
            item,
            body,
            EventProject::FromItem,
            None,
            NotificationSuppression::default(),
            true,
        )
    }

    /// Emits an expiry marker: the card as stored, so no status lookup and no
    /// before-state (the notice of a marker goes to the asker only).
    pub(crate) fn emit_marker(
        &mut self,
        board: BoardId,
        item: ItemId,
        body: EventBody,
    ) -> Result<()> {
        self.emit_inner(
            board,
            Some(item),
            body,
            EventProject::FromItem,
            None,
            NotificationSuppression::default(),
            false,
        )
    }

    pub(crate) fn emit_suppressing_recipients(
        &mut self,
        board: impl Into<Option<BoardId>>,
        item: Option<ItemId>,
        body: EventBody,
        suppressed_recipients: &[AgentId],
    ) -> Result<()> {
        self.emit_inner(
            board,
            item,
            body,
            EventProject::FromItem,
            None,
            NotificationSuppression {
                recipients: suppressed_recipients,
                ..NotificationSuppression::default()
            },
            true,
        )
    }

    pub(crate) fn emit_suppressing_mentions(
        &mut self,
        board: BoardId,
        item: Option<ItemId>,
        body: EventBody,
        suppressed_mentions: &[AgentId],
    ) -> Result<()> {
        self.emit_inner(
            board,
            item,
            body,
            EventProject::FromItem,
            None,
            NotificationSuppression {
                mentions: suppressed_mentions,
                ..NotificationSuppression::default()
            },
            true,
        )
    }

    pub(crate) fn emit_with_before(
        &mut self,
        board: impl Into<Option<BoardId>>,
        item: Option<ItemId>,
        body: EventBody,
        mut before: ItemDetail,
    ) -> Result<()> {
        if before.subscribers.is_empty() && !before.card.subscriber_ids.is_empty() {
            before.subscribers = item_subscribers(self.conn, before.card.id)?;
        }
        self.emit_inner(
            board,
            item,
            body,
            EventProject::FromItem,
            Some(&before),
            NotificationSuppression::default(),
            true,
        )
    }

    pub(crate) fn emit_with_project(
        &mut self,
        board: impl Into<Option<BoardId>>,
        item: Option<ItemId>,
        body: EventBody,
        project: Option<ProjectId>,
    ) -> Result<()> {
        self.emit_inner(
            board,
            item,
            body,
            EventProject::Explicit(project),
            None,
            NotificationSuppression::default(),
            true,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "The wrappers pass only the options they use."
    )]
    fn emit_inner(
        &mut self,
        board: impl Into<Option<BoardId>>,
        item: Option<ItemId>,
        mut body: EventBody,
        project_override: EventProject,
        before: Option<&ItemDetail>,
        suppression: NotificationSuppression<'_>,
        project_status: bool,
    ) -> Result<()> {
        let board = board.into();
        let tag = EventTag(rand::random());
        if let EventBody::AgentRegistered { agent } | EventBody::AgentUpdated { agent } = &mut body
        {
            agent.delivery_channels.clear();
        }
        match &mut body {
            EventBody::ItemCreated { item, .. }
            | EventBody::ItemUpdated { item, .. }
            | EventBody::ItemMoved { item, .. }
            | EventBody::ItemBoardChanged { item, .. }
            | EventBody::ItemClaimed { item, .. }
            | EventBody::ItemReleased { item, .. }
            | EventBody::OwnerChanged { item, .. }
            | EventBody::SubscribersChanged { item, .. }
            | EventBody::DescriptionRevisionsPurged { item }
                if project_status =>
            {
                project_status_category(self.conn, item)?;
            }
            EventBody::ItemUpdated { item, .. }
            | EventBody::AttachmentAdded { item, .. }
            | EventBody::AttachmentRemoved { item, .. } => {
                crate::milestones::project_milestones(self.conn, [item])?;
            }
            _ => {}
        }
        let mut body_json = serde_json::to_value(&body).map_err(json_error)?;
        strip_presence(&mut body_json);
        body = serde_json::from_value(body_json.clone()).map_err(json_error)?;
        let data = &body_json["data"];
        let project_id = match project_override {
            EventProject::Explicit(project) => project.map(|project| project.to_string()),
            EventProject::FromItem if body.kind() == board_core::EventKind::ItemDeleted => data
                .get("project_id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            EventProject::FromItem => {
                if let Some(item) = item {
                    self.conn
                        .query_row(
                            "SELECT project_id FROM items WHERE id=?",
                            [item.to_string()],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(error)?
                        .flatten()
                } else {
                    None
                }
            }
        };
        let from_project_id = if body.kind() == board_core::EventKind::ItemUpdated {
            data.get("changes")
                .and_then(serde_json::Value::as_array)
                .and_then(|changes| {
                    changes.iter().find_map(|change| {
                        (change.get("field").and_then(serde_json::Value::as_str)
                            == Some("project_id"))
                        .then(|| {
                            change
                                .get("from")
                                .and_then(serde_json::Value::as_object)
                                .and_then(|item| item.get("id"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .flatten()
                    })
                })
        } else {
            None
        };
        let actor_parent = self
            .ctx
            .actor
            .id()
            .map(|actor| {
                self.conn
                    .query_row(
                        "SELECT parent FROM agents WHERE id=?",
                        [actor.to_string()],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .map_err(error)?
                    .map(|parent| parent.parse().map_err(invalid))
                    .transpose()
            })
            .transpose()?
            .flatten();
        let via = self
            .ctx
            .actor
            .is_on_behalf_of()
            .then_some(board_core::EventVia::LocalAdmin);
        let client_session = self.ctx.stored_client_session();
        self.conn.execute("INSERT INTO events(tag,at,board_id,item_id,project_id,from_project_id,actor,actor_name,actor_parent,via,surface,client_session,kind,data) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)", params![tag.0,self.ctx.now.0,board.map(|v|v.to_string()),item.map(|v|v.to_string()),project_id,from_project_id,self.ctx.actor.id().map(|v|v.to_string()),self.ctx.actor.name(),actor_parent.map(|v: AgentId|v.to_string()),via.as_ref().map(enum_text).transpose()?,self.ctx.stored_surface().map(board_core::Surface::as_str),client_session,body.kind().as_str(),encode(data)?]).map_err(error)?;
        let event = Event {
            seq: Seq(u64::try_from(self.conn.last_insert_rowid()).map_err(invalid)?),
            tag,
            at: self.ctx.now,
            actor: self.ctx.actor.id(),
            actor_name: self.ctx.actor.name().to_owned(),
            actor_parent,
            via,
            board,
            item,
            body,
            surface: self.ctx.stored_surface(),
            client_session: client_session.map(str::to_owned),
            redacted: false,
        };
        crate::event_scope::record(self.conn, integer(event.seq.0)?, event.board_scope())?;
        let mentions_changed = match &event.body {
            EventBody::ItemCreated {
                changes: Some(changes),
                ..
            }
            | EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            }
            | EventBody::CommentAdded {
                changes: Some(changes),
                ..
            }
            | EventBody::CommentEdited {
                changes: Some(changes),
                ..
            } => changes
                .iter()
                .any(|change| matches!(change, board_core::ItemChange::Mentions { .. })),
            _ => false,
        };
        if mentions_changed {
            let item = event
                .item
                .ok_or_else(|| StoreError::Internal("mention event requires an item".into()))?;
            self.conn
                .execute(
                    "INSERT INTO mention_events(seq,item,actor,at) VALUES(?,?,?,?)",
                    params![
                        integer(event.seq.0)?,
                        item.to_string(),
                        event.actor.map(|actor| actor.to_string()),
                        event.at.0
                    ],
                )
                .map_err(error)?;
        }
        crate::inbox::notify_event(self, &event, before, suppression)?;
        self.events.push(Arc::new(event));
        Ok(())
    }
    pub(crate) fn counter(&mut self, parent: TaskId, delta: i64, open: i64) -> Result<()> {
        if delta == 0 && open == 0 {
            return Ok(());
        }
        let mut item: ItemDetail = one(self.conn, "items", parent, "parent item")?;
        item.card.child_count = Some(
            item.card
                .child_count
                .unwrap_or(0)
                .checked_add_signed(delta)
                .ok_or_else(|| StoreError::Internal("invalid child count".into()))?,
        );
        item.card.open_child_count = Some(
            item.card
                .open_child_count
                .unwrap_or(0)
                .checked_add_signed(open)
                .ok_or_else(|| StoreError::Internal("invalid open child count".into()))?,
        );
        save_item(self.conn, &item, None)?;
        self.emit(
            item.card.board_id,
            Some(parent.into()),
            EventBody::ItemCounters {
                item_id: parent.into(),
                comment_count: item.card.comment_count,
                child_count: item.card.child_count,
                open_child_count: item.card.open_child_count,
                task_count: item.card.task_count,
                open_task_count: item.card.open_task_count,
            },
        )
    }
}
