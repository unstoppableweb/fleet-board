//! Private positions for capped hosted event scans.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

use board_core::{
    ActivityQuery, ActivitySince, AgentId, Cursor, EventTag, ItemId, PageRequest, Seq, StoreId,
};
use board_store::{EventFilter, StoreError};
use rusqlite::Connection;

use crate::{Result, db};

const CAPACITY: usize = 4_096;
// Durable SQLite row IDs fit in i64. The high bit reserves a separate
// namespace while preserving the existing Cursor representation.
const PRIVATE: u64 = 1 << 63;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Poll(EventFilter),
    History(AgentId, ItemId, Option<ActivitySince>, bool),
    Activity(AgentId, ActivityQuery),
}

#[derive(Debug, Default)]
struct Slots {
    entries: HashMap<Cursor, (Cursor, Scope)>,
    order: VecDeque<Cursor>,
}

#[derive(Debug, Default)]
pub(crate) struct Continuations(Mutex<Slots>);

impl Continuations {
    pub(crate) fn resolve(
        &self,
        conn: &Connection,
        timeline: StoreId,
        token: Cursor,
        scope: &Scope,
    ) -> Result<Cursor> {
        let position = if token.seq.0 & PRIVATE != 0 {
            let slots = self.0.lock().map_err(db::invalid)?;
            match slots.entries.get(&token) {
                Some((position, owner)) if owner == scope => *position,
                _ => return Err(StoreError::SnapshotRequired),
            }
        } else {
            token
        };
        db::check_cursor(conn, timeline, &position)?;
        Ok(position)
    }

    pub(crate) fn issue(&self, position: Cursor, scope: Scope) -> Result<Cursor> {
        let mut slots = self.0.lock().map_err(db::invalid)?;
        let token = loop {
            let token = Cursor {
                store_id: position.store_id,
                seq: Seq(rand::random::<u64>() | PRIVATE),
                tag: EventTag(rand::random()),
            };
            if !slots.entries.contains_key(&token) {
                break token;
            }
        };
        if slots.entries.len() == CAPACITY
            && let Some(expired) = slots.order.pop_front()
        {
            slots.entries.remove(&expired);
        }
        slots.entries.insert(token, (position, scope));
        slots.order.push_back(token);
        Ok(token)
    }

    pub(crate) fn page_after(
        &self,
        conn: &Connection,
        timeline: StoreId,
        request: &PageRequest,
        scope: &Scope,
    ) -> Result<Option<u64>> {
        let Some(token) = request
            .after
            .as_ref()
            .and_then(|token| serde_json::from_str::<Cursor>(&token.0).ok())
        else {
            return Ok(None);
        };
        if token.seq.0 & PRIVATE == 0 {
            return Err(StoreError::SnapshotRequired);
        }
        PageRequest::new(Some(request.limit), None).map_err(db::invalid)?;
        Ok(Some(self.resolve(conn, timeline, token, scope)?.seq.0))
    }
}
