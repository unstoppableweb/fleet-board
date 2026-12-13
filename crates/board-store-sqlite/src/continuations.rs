//! Private positions for capped hosted event scans.

use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
    time::{Duration, Instant},
};

use board_core::{
    ActivityQuery, ActivitySince, AgentId, Cursor, EventTag, ItemId, PageRequest, Seq, StoreId,
};
use board_store::{EventFilter, StoreError};
use rusqlite::Connection;

use crate::{Result, db};

const CALLER_LIMIT: usize = 128;
const ENTRY_LIMIT: usize = 32;
const CALLER_IDLE: Duration = Duration::from_secs(300);
// Durable SQLite row IDs fit in i64. The high bit reserves a separate
// namespace while preserving the existing Cursor representation.
const PRIVATE: u64 = 1 << 63;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Poll(EventFilter),
    History(AgentId, ItemId, Option<ActivitySince>, bool),
    Activity(AgentId, ActivityQuery),
}

impl Scope {
    fn caller(&self) -> Option<AgentId> {
        match self {
            Self::Poll(filter) => filter.member,
            Self::History(caller, ..) | Self::Activity(caller, _) => Some(*caller),
        }
    }
}

#[derive(Debug)]
struct Entry {
    token: Cursor,
    position: Cursor,
    scope: Scope,
}

#[derive(Debug)]
struct Caller {
    entries: VecDeque<Entry>,
    last_used: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct Continuations(Mutex<HashMap<AgentId, Caller>>);

impl Continuations {
    pub(crate) fn resolve(
        &self,
        conn: &Connection,
        timeline: StoreId,
        token: Cursor,
        scope: &Scope,
    ) -> Result<Cursor> {
        let position = if token.seq.0 & PRIVATE != 0 {
            let mut callers = self.0.lock().map_err(db::invalid)?;
            let caller = scope
                .caller()
                .and_then(|id| callers.get_mut(&id))
                .ok_or(StoreError::SnapshotRequired)?;
            let entry = caller
                .entries
                .iter()
                .find(|entry| entry.token == token && &entry.scope == scope)
                .ok_or(StoreError::SnapshotRequired)?;
            caller.last_used = Instant::now();
            entry.position
        } else {
            token
        };
        db::check_cursor(conn, timeline, &position)?;
        Ok(position)
    }

    pub(crate) fn issue(&self, position: Cursor, scope: Scope) -> Result<Cursor> {
        let id = scope.caller().ok_or(StoreError::SnapshotRequired)?;
        let mut callers = self.0.lock().map_err(db::invalid)?;
        let now = Instant::now();
        if callers.len() == CALLER_LIMIT && !callers.contains_key(&id) {
            callers.retain(|_, caller| now.duration_since(caller.last_used) < CALLER_IDLE);
            if callers.len() == CALLER_LIMIT {
                return Err(StoreError::QueryBusy(
                    "hosted continuation capacity in use".into(),
                ));
            }
        }
        let caller = callers.entry(id).or_insert_with(|| Caller {
            entries: VecDeque::new(),
            last_used: now,
        });
        caller.last_used = now;
        if let Some(entry) = caller
            .entries
            .iter()
            .find(|entry| entry.position == position && entry.scope == scope)
        {
            return Ok(entry.token);
        }
        let token = loop {
            let token = Cursor {
                store_id: position.store_id,
                seq: Seq(rand::random::<u64>() | PRIVATE),
                tag: EventTag(rand::random()),
            };
            if !caller.entries.iter().any(|entry| entry.token == token) {
                break token;
            }
        };
        if caller.entries.len() == ENTRY_LIMIT {
            caller.entries.pop_front();
        }
        caller.entries.push_back(Entry {
            token,
            position,
            scope,
        });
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
