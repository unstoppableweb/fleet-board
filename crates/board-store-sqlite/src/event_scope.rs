//! The `event_scope_boards` index: one row for each board that an event
//! needs access to, as `Event::board_scope` names them.
//!
//! An event with an empty scope has no rows, so a read that joins on
//! the index never selects it.

use board_core::{BoardId, EventBody};
use rusqlite::{Connection, params};

use crate::{Result, db};

/// Events that one backfill step reads.
const BACKFILL_BATCH: i64 = 1000;

/// The distinct boards of `scope`, in id order.
#[must_use]
pub(crate) fn distinct(mut scope: Vec<BoardId>) -> Vec<BoardId> {
    scope.sort_unstable();
    scope.dedup();
    scope
}

/// Writes the index rows of one event in the caller's transaction.
pub(crate) fn record(conn: &Connection, seq: i64, scope: Vec<BoardId>) -> Result<()> {
    let mut insert = conn
        .prepare_cached("INSERT OR IGNORE INTO event_scope_boards(seq,board_id) VALUES(?,?)")
        .map_err(db::error)?;
    for board in distinct(scope) {
        insert
            .execute(params![seq, board.to_string()])
            .map_err(db::error)?;
    }
    Ok(())
}

/// Writes the index rows of every stored event, in `seq` order and in
/// batches, so memory stays bounded. A row that exists is kept.
pub(crate) fn backfill(conn: &Connection) -> Result<()> {
    let mut read = conn
        .prepare("SELECT seq,board_id,kind,data FROM events WHERE seq>? ORDER BY seq LIMIT ?")
        .map_err(db::error)?;
    let mut after = 0_i64;
    loop {
        let rows = read
            .query_map(params![after, BACKFILL_BATCH], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(db::error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db::error)?;
        let Some(&(last, ..)) = rows.last() else {
            return Ok(());
        };
        for (seq, board, kind, data) in rows {
            record(conn, seq, stored_scope(board.as_deref(), &kind, &data))?;
        }
        after = last;
    }
}

/// The boards of a stored event. An event that does not decode has
/// none, so no read selects it.
fn stored_scope(board: Option<&str>, kind: &str, data: &str) -> Vec<BoardId> {
    let decode = || {
        let board = board.map(str::parse::<BoardId>).transpose().ok()?;
        let body = EventBody::decode(kind, serde_json::from_str(data).ok()?).ok()??;
        Some(body.board_scope(board))
    };
    decode().unwrap_or_default()
}
