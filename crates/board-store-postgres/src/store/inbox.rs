use std::sync::Arc;

use board_core::{AgentId, Cursor, EventTag, InboxEvent, PageRequest, Seq, StoreId};
use board_store::StoreError;

use super::{
    Conn, Result,
    db::{col, decode, invalid, unsigned},
};

pub(super) fn head(conn: &mut Conn<'_, '_>, store_id: StoreId, agent: AgentId) -> Result<Cursor> {
    let row = conn
        .opt(
            "SELECT inbox_seq,inbox_tag FROM @.agents WHERE id=$1",
            &[&agent.to_string()],
        )?
        .ok_or(StoreError::NotFound { what: "agent" })?;
    Ok(Cursor {
        store_id,
        seq: Seq(unsigned(col(&row, 0)?)?),
        tag: EventTag(u32::try_from(col::<i64>(&row, 1)?).map_err(invalid)?),
    })
}

pub(super) fn after(
    conn: &mut Conn<'_, '_>,
    store: StoreId,
    agent: AgentId,
    cursor: Cursor,
    limit: u32,
) -> Result<Vec<Arc<InboxEvent>>> {
    PageRequest::new(Some(limit), None)?;
    if cursor.store_id != store {
        return Err(StoreError::SnapshotRequired);
    }
    let latest = head(conn, store, agent)?;
    let recipient = agent.to_string();
    let seq = i64::try_from(cursor.seq.0).map_err(|_| StoreError::SnapshotRequired)?;
    if cursor != latest
        && cursor != Cursor::start(store)
        && !conn.flag(
            "SELECT EXISTS(SELECT 1 FROM @.inbox_events WHERE recipient=$1 AND seq=$2 AND tag=$3)",
            &[&recipient, &seq, &i64::from(cursor.tag.0)],
        )?
    {
        return Err(StoreError::SnapshotRequired);
    }
    conn.rows(
        "SELECT data FROM @.inbox_events WHERE recipient=$1 AND seq>$2 ORDER BY seq LIMIT $3",
        &[&recipient, &seq, &i64::from(limit)],
    )?
    .iter()
    .map(|row| Ok(Arc::new(decode(col(row, 0)?)?)))
    .collect()
}
