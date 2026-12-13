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

const CALLER_LIMIT: usize = 128;
const ENTRY_LIMIT: usize = 32;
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
    delivered: Cursor,
    scope: Scope,
}

#[derive(Debug)]
struct Caller {
    entries: VecDeque<Entry>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct Cache {
    callers: HashMap<AgentId, Caller>,
    clock: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Continuations(Mutex<Cache>);

impl Continuations {
    pub(crate) fn resolve(
        &self,
        conn: &Connection,
        timeline: StoreId,
        token: Cursor,
        scope: &Scope,
    ) -> Result<(Cursor, Cursor)> {
        let (position, delivered) = if token.seq.0 & PRIVATE != 0 {
            self.cached_position(token, scope)?
        } else {
            (token, token)
        };
        db::check_cursor(conn, timeline, &position)?;
        Ok((position, delivered))
    }

    fn cached_position(&self, token: Cursor, scope: &Scope) -> Result<(Cursor, Cursor)> {
        let mut cache = self.0.lock().map_err(db::invalid)?;
        let Cache { callers, clock } = &mut *cache;
        let caller = scope
            .caller()
            .and_then(|id| callers.get_mut(&id))
            .ok_or(StoreError::SnapshotRequired)?;
        let entry = caller
            .entries
            .iter()
            .find(|entry| entry.token == token && &entry.scope == scope)
            .ok_or(StoreError::SnapshotRequired)?;
        *clock += 1;
        caller.last_used = *clock;
        Ok((entry.position, entry.delivered))
    }

    pub(crate) fn delivered_token(
        &self,
        token: Cursor,
        filter: &EventFilter,
        delivered: Cursor,
    ) -> Result<Cursor> {
        let scope = Scope::Poll(filter.clone());
        // A token evicted after its scan leaves the page its last delivered
        // durable cursor, which the next page resumes after.
        let (position, previous) = match self.cached_position(token, &scope) {
            Ok(found) => found,
            Err(StoreError::SnapshotRequired) => return Ok(delivered),
            Err(error) => return Err(error),
        };
        if delivered == previous {
            return Ok(token);
        }
        // Keep any token from a reset response bound to its own delivered position.
        self.issue(position, delivered, scope)
    }

    pub(crate) fn issue(
        &self,
        position: Cursor,
        delivered: Cursor,
        scope: Scope,
    ) -> Result<Cursor> {
        let id = scope.caller().ok_or(StoreError::SnapshotRequired)?;
        let mut cache = self.0.lock().map_err(db::invalid)?;
        let Cache { callers, clock } = &mut *cache;
        if callers.len() == CALLER_LIMIT
            && !callers.contains_key(&id)
            && let Some(oldest) = callers
                .iter()
                .min_by_key(|(_, caller)| caller.last_used)
                .map(|(&id, _)| id)
        {
            callers.remove(&oldest);
        }
        *clock += 1;
        let caller = callers.entry(id).or_insert_with(|| Caller {
            entries: VecDeque::new(),
            last_used: *clock,
        });
        caller.last_used = *clock;
        if let Some(entry) = caller.entries.iter().find(|entry| {
            entry.position == position && entry.delivered == delivered && entry.scope == scope
        }) {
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
            delivered,
            scope,
        });
        Ok(token)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn len(&self) -> usize {
        self.0.lock().map_or(0, |cache| {
            cache
                .callers
                .values()
                .map(|caller| caller.entries.len())
                .sum()
        })
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn clear(&self) {
        if let Ok(mut cache) = self.0.lock() {
            cache.callers.clear();
        }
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
        Ok(Some(self.resolve(conn, timeline, token, scope)?.0.seq.0))
    }
}
