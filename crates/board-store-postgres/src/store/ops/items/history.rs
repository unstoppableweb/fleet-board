//! Item history, activity and mention reads, as in the SQLite store: one
//! keyset-paged statement each, on the `events` and `mentions` indexes. A
//! hosted read checks the item or board for its member and keeps only
//! the events whose boards the member has access to, before the limit.

use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, ActivitySince, AgentId, AgentRef, BoardId,
    BoardRef, CommentId, Cursor, Event, ItemCard, ItemId, ItemKey, ItemRef, MentionListItem,
    MentionSource, Page, PageRequest, PageToken, ProjectId, StoreId, Timestamp,
};
use board_store::{HostedActivityRequest, StoreError};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Instant,
};

use super::{Query, member_item};
use crate::store::{
    Conn, Result,
    db::{
        EVENT_COLUMNS, check_cursor, col, decode, encode, event, head, integer, invalid, json_error,
    },
    ops::{page, token},
};

/// The page token of a newest-first list. It is an object, and a forward
/// token is an array or a number, so a token of the other order does not
/// decode. It names the read, the item and the `since` that made it: a
/// read refuses a token that another one made.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewestToken<T> {
    newest_first: T,
    read: NewestRead,
    item: String,
    since: Option<NewestSince>,
}

/// The read that made a newest-first token.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NewestRead {
    Comments,
    History,
}

/// The `since` bound of the history read that made a newest-first token.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NewestSince {
    Cursor(Cursor),
    At(i64),
}

pub(super) fn newest<P>(
    position: P,
    read: NewestRead,
    item: ItemId,
    since: Option<NewestSince>,
) -> NewestToken<P> {
    NewestToken {
        newest_first: position,
        read,
        item: item.to_string(),
        since,
    }
}

/// The newest-first token of a request. A token that another read, item
/// or `since` made is `Invalid`; the text carries no token content.
pub(super) fn newest_token<P: DeserializeOwned>(
    request: &PageRequest,
    read: NewestRead,
    item: ItemId,
    since: Option<NewestSince>,
) -> Result<Option<P>> {
    let Some(found) = token::<NewestToken<serde_json::Value>>(request)? else {
        return Ok(None);
    };
    if found.read != read || found.item != item.to_string() || found.since != since {
        return Err(StoreError::Invalid(
            "the page token belongs to another read".into(),
        ));
    }
    serde_json::from_value(found.newest_first)
        .map(Some)
        .map_err(invalid)
}

/// Keeps the events of the boards that `member` is in (see [`visible`]).
fn granted(query: &mut Query, member: Option<AgentId>) {
    if let Some(member) = member {
        query.bind(
            " AND board_id IN (SELECT board_id FROM @.board_members WHERE agent_id=?)",
            member.to_string(),
        );
    }
}

/// An item's history leaves out the departure record of a cross-board move.
const NO_DEPARTURE: &str = " AND CASE WHEN kind='item_board_changed' \
    THEN data::jsonb->'departure' IS DISTINCT FROM 'true'::jsonb ELSE true END";

/// The lower bound of a read: an event cursor (checked) or a time.
fn since(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    since: Option<ActivitySince>,
) -> Result<(u64, Option<i64>)> {
    match since {
        Some(ActivitySince::Cursor(cursor)) => {
            check_cursor(c, store, &cursor)?;
            Ok((cursor.seq.0, None))
        }
        Some(ActivitySince::Timestamp(at)) => Ok((0, Some(at.0))),
        None => Ok((0, None)),
    }
}

/// The events of one statement, with the live attachments of the
/// comments that they carry (a reader's own boards only, for a member).
fn events(c: &mut Conn<'_, '_>, query: &Query, member: Option<AgentId>) -> Result<Vec<Event>> {
    let mut events = query
        .rows(c)?
        .iter()
        .map(event)
        .collect::<Result<Vec<_>>>()?;
    super::attachments::hydrate_comment_events(c, &mut events, member)?;
    Ok(events)
}

/// A hosted event read: its member, the store's scan positions and the
/// time at which a scan past withheld events returns what it has.
pub(in crate::store) struct Scan {
    pub(in crate::store) member: AgentId,
    pub(in crate::store) scans: std::sync::Arc<Scans>,
    pub(in crate::store) stop: Instant,
    /// The progress of the scan, which it publishes before each next batch
    /// and when it returns.
    pub(in crate::store) done: Arc<Mutex<Progress>>,
}

/// The page of a scan from the events that it kept and the seq of the last
/// event that it read, when it stopped.
pub(in crate::store) type Finish =
    Arc<dyn Fn(Vec<Event>, Option<u64>) -> Result<Page<Event>> + Send + Sync>;

/// A scan's page builder and its latest kept events with the seq where it
/// stopped. A scan token is made only for the page that a read returns.
#[derive(Default)]
pub(in crate::store) struct Progress {
    pub(in crate::store) finish: Option<Finish>,
    found: Option<(Vec<Event>, Option<u64>)>,
    /// Set by the first path that builds the page of the read.
    taken: bool,
}

impl Progress {
    /// The page so far, when the scan read one batch and no path built the
    /// page of the read.
    pub(in crate::store) fn page(&mut self) -> Option<Result<Page<Event>>> {
        if self.taken {
            return None;
        }
        let (finish, (kept, at)) = (self.finish.take()?, self.found.take()?);
        self.taken = true;
        Some(finish(kept, at))
    }

    /// The page at the end of the scan, or `QueryBudget` when a path built
    /// the page of the read.
    fn end(&mut self, finish: &Finish, kept: Vec<Event>, at: Option<u64>) -> Result<Page<Event>> {
        if std::mem::replace(&mut self.taken, true) {
            return Err(StoreError::QueryBudget(String::new()));
        }
        finish(kept, at)
    }
}

/// One member's scan tokens, each with its read and position, and when
/// the member last used one.
type Member = (u64, VecDeque<(PageToken, String, PageToken)>);

/// The private positions of hosted scans that stop past withheld events:
/// opaque tokens, each bound to its member and read. Each member keeps
/// its 32 newest tokens, and the store the 128 members that used one
/// last.
#[derive(Default)]
pub(in crate::store) struct Scans(Mutex<(u64, HashMap<Option<AgentId>, Member>)>);

const SCAN_TOKEN: &str = "\"scan:";

impl Scans {
    /// The request that a scan token of this member and read stands for.
    pub(in crate::store) fn resolve(
        &self,
        member: impl Into<Option<AgentId>>,
        read: &str,
        request: &PageRequest,
    ) -> Result<PageRequest> {
        let Some(token) = request
            .after
            .as_ref()
            .filter(|t| t.0.starts_with(SCAN_TOKEN))
        else {
            return Ok(request.clone());
        };
        let mut scans = self.0.lock().map_err(invalid)?;
        let (clock, members) = &mut *scans;
        let entries = members
            .get_mut(&member.into())
            .ok_or(StoreError::SnapshotRequired)?;
        let found = entries.1.iter().find(|s| s.0 == *token && s.1 == read);
        let after = Some(found.ok_or(StoreError::SnapshotRequired)?.2.clone());
        *clock += 1;
        entries.0 = *clock;
        Ok(PageRequest {
            after,
            ..request.clone()
        })
    }

    /// The token of a member's read at `position`: the existing one,
    /// or a new one.
    pub(in crate::store) fn issue(
        &self,
        member: impl Into<Option<AgentId>>,
        read: String,
        position: PageToken,
    ) -> Result<PageToken> {
        let member = member.into();
        let mut scans = self.0.lock().map_err(invalid)?;
        let (clock, members) = &mut *scans;
        let oldest = members.iter().min_by_key(|(_, m)| m.0).map(|(id, _)| *id);
        if let Some(oldest) =
            oldest.filter(|_| members.len() >= 128 && !members.contains_key(&member))
        {
            members.remove(&oldest);
        }
        *clock += 1;
        let entries = members.entry(member).or_default();
        entries.0 = *clock;
        if let Some(found) = entries.1.iter().find(|s| s.1 == read && s.2 == position) {
            return Ok(found.0.clone());
        }
        if entries.1.len() >= 32 {
            entries.1.pop_front();
        }
        let token = PageToken(format!("{SCAN_TOKEN}{:032x}\"", rand::random::<u128>()));
        entries.1.push_back((token.clone(), read, position));
        Ok(token)
    }
}

/// The member and the scan positions of a hosted read.
type Issuer = Option<(AgentId, Arc<Scans>)>;

/// The scan token of a page that stopped at `position`, when it did.
fn resume(
    page: &mut Page<Event>,
    scan: &Issuer,
    (read, position): (&str, Option<PageToken>),
) -> Result<()> {
    if let (Some((member, scans)), Some(position)) = (scan, position) {
        page.next = Some(scans.issue(*member, read.to_owned(), position)?);
    }
    Ok(())
}

/// The issuer of a hosted read's tokens.
fn issuer(scan: Option<&Scan>) -> Issuer {
    scan.map(|scan| (scan.member, Arc::clone(&scan.scans)))
}

/// Reads with `visible` and builds the page; a hosted read keeps its page
/// builder with its progress first.
pub(in crate::store) fn scanned(
    c: &mut Conn<'_, '_>,
    (scan, limit): (Option<&Scan>, u32),
    read: impl FnMut(&mut Conn<'_, '_>, Option<u64>) -> Result<Vec<Event>>,
    finish: &Finish,
) -> Result<Page<Event>> {
    if let Some(scan) = scan {
        scan.done.lock().map_err(invalid)?.finish = Some(Arc::clone(finish));
    }
    let (found, stopped) = visible(c, (scan, limit), read)?;
    match scan {
        Some(scan) => scan
            .done
            .lock()
            .map_err(invalid)?
            .end(finish, found, stopped),
        None => finish(found, stopped),
    }
}

/// Whether a statement ended at its time limit.
fn ended(error: &StoreError) -> bool {
    matches!(error, StoreError::QueryBudget(_))
        || matches!(error, StoreError::Unavailable(text) if text == crate::store::CANCELED)
}

/// The events of `read` (at most `limit` + 1 per batch, past an optional
/// seq bound) that a hosted member may see: the member is in every board
/// that an event names, as for a cross-board move, relation or duplicate.
/// A batch with withheld events reads the next one past it, with the grants
/// of its boards in one statement. After the first event, the scan ends
/// each statement by its stop time; at that time, or when a statement
/// ends at its limit, it returns what it has and the seq of the last
/// event that it read. Its progress, the result too, is in `scan.done`
/// before the transaction ends.
pub(in crate::store) fn visible(
    c: &mut Conn<'_, '_>,
    (scan, limit): (Option<&Scan>, u32),
    mut read: impl FnMut(&mut Conn<'_, '_>, Option<u64>) -> Result<Vec<Event>>,
) -> Result<(Vec<Event>, Option<u64>)> {
    let Some(scan) = scan else {
        return Ok((read(c, None)?, None));
    };
    let want = usize::try_from(limit).map_err(invalid)? + 1;
    let mut grants = super::relations::Grants::new(scan.member);
    let (mut kept, mut examined) = (Vec::new(), None);
    let publish = |found: (Vec<Event>, Option<u64>)| -> Result<()> {
        scan.done.lock().map_err(invalid)?.found = Some(found);
        Ok(())
    };
    let stopped = loop {
        let left = scan
            .stop
            .saturating_duration_since(Instant::now())
            .as_millis();
        if examined.is_some() {
            if left == 0 {
                break examined;
            }
            publish((kept.clone(), examined))?;
        }
        let limit = format!("SET LOCAL statement_timeout = {left}");
        let limited = examined.map_or(Ok(0), |_| c.exec(&limit, &[]));
        let batch = limited.and_then(|_| read(c, examined)).and_then(|batch| {
            let boards: Vec<_> = batch.iter().flat_map(Event::board_scope).collect();
            grants.load(c, &boards).map(|()| batch)
        });
        let batch = match batch {
            Err(error) if examined.is_some() && ended(&error) => break examined,
            batch => batch?,
        };
        let (more, mut done) = (batch.len() >= want, None);
        for event in batch {
            if examined.is_some() && Instant::now() >= scan.stop {
                done = Some(examined);
                break;
            }
            examined = Some(event.seq.0);
            if grants.all(c, &event.board_scope())? {
                kept.push(event);
                if kept.len() >= want {
                    done = Some(None);
                    break;
                }
            }
        }
        match done {
            Some(stopped) => break stopped,
            None if !more => break None,
            None => {}
        }
    };
    publish((kept.clone(), stopped))?;
    Ok((kept, stopped))
}

/// An item's events in sequence order, or newest first (`since` is then
/// the lower bound and the token pages to older events). Owner
/// activity is not history.
pub(in crate::store) fn history(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (item, bound, newest_first, scan): (ItemId, Option<ActivitySince>, bool, Option<Scan>),
    request: &PageRequest,
) -> Result<Page<Event>> {
    let member = scan.as_ref().map(|s| s.member);
    if let Some(member) = member {
        member_item(c, &ItemRef::Id(item), member)?;
    }
    let mark = bound.map(|since| match since {
        ActivitySince::Cursor(cursor) => NewestSince::Cursor(cursor),
        ActivitySince::Timestamp(at) => NewestSince::At(at.0),
    });
    let key = format!("history {item} {newest_first} {}", encode(&mark)?);
    let request = &match &scan {
        Some(scan) => scan.scans.resolve(scan.member, &key, request)?,
        None => request.clone(),
    };
    let token: Option<u64> = if newest_first {
        newest_token(request, NewestRead::History, item, mark)?
    } else {
        token(request)?
    };
    let (since_seq, since_at) = since(c, store, bound)?;
    let cursor = head(c, store)?;
    let read = |c: &mut Conn<'_, '_>, bound: Option<u64>| {
        let (after, before) = if newest_first {
            (since_seq, bound.or(token))
        } else {
            (bound.or(token).unwrap_or(0).max(since_seq), None)
        };
        let mut query = Query::new(&format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE "));
        query.bind("item_id=?", item.to_string());
        query.bind(" AND seq>?", integer(after)?);
        query.push(" AND kind<>'owner_activity'");
        query.push(NO_DEPARTURE);
        if let Some(before) = before {
            query.bind(" AND seq<?", integer(before)?);
        }
        if let Some(at) = since_at {
            query.bind(" AND at>=?", at);
        }
        granted(&mut query, member);
        query.push(if newest_first {
            " ORDER BY seq DESC"
        } else {
            " ORDER BY seq"
        });
        query.bind(" LIMIT ?", i64::from(request.limit) + 1);
        events(c, &query, member)
    };
    let (owned, issuer) = (request.clone(), issuer(scan.as_ref()));
    let finish: Finish = Arc::new(move |mut found: Vec<Event>, stopped: Option<u64>| {
        let request = &owned;
        if member.is_some() {
            // A member sees no dependency count on an event card.
            for event in &mut found {
                event.body.clear_dependency_counts();
            }
        }
        let mut found = if newest_first {
            page(found, request, cursor, |e: &Event| {
                newest(e.seq.0, NewestRead::History, item, mark)
            })?
        } else {
            page(found, request, cursor, |e: &Event| e.seq.0)?
        };
        let position = |at| encode(&newest(at, NewestRead::History, item, mark));
        let position = |at: u64| {
            if newest_first {
                position(at)
            } else {
                encode(&at)
            }
        };
        let position = stopped.map(position).transpose()?.map(PageToken);
        resume(&mut found, &issuer, (&key, position))?;
        Ok(found)
    });
    scanned(c, (scan.as_ref(), request.limit), read, &finish)
}

/// The event kinds and change filters of an activity query.
struct Filters {
    after: Option<u64>,
    since_seq: u64,
    since_at: Option<i64>,
    kinds: Vec<String>,
    extra: Vec<&'static str>,
    activity: board_core::ActivityFilters,
}

impl Filters {
    fn apply(&self, query: &mut Query) -> Result<()> {
        query.push(" AND kind<>'owner_activity'");
        query.bind(" AND seq>?", integer(self.since_seq)?);
        if let Some(after) = self.after {
            query.bind(" AND seq<?", integer(after)?);
        }
        if let Some(at) = self.since_at {
            query.bind(" AND at>=?", at);
        }
        if let Some(source) = self.activity.source {
            query.bind(" AND actor=?", source.to_string());
        }
        if let Some(boards) = &self.activity.boards {
            query.bind(
                " AND board_id=ANY(?::text[])",
                boards.iter().map(ToString::to_string).collect::<Vec<_>>(),
            );
        }
        if let Some(projects) = &self.activity.projects {
            let projects = projects.iter().map(ToString::to_string).collect::<Vec<_>>();
            query.bind(" AND (project_id=ANY(?::text[])", projects.clone());
            query.bind(" OR from_project_id=ANY(?::text[]))", projects);
        }
        let extra = self.extra.join(" OR ");
        match (self.kinds.is_empty(), self.extra.is_empty()) {
            (false, false) => {
                query.bind(" AND (kind=ANY(?::text[])", self.kinds.clone());
                query.push(&format!(" OR {extra})"));
            }
            (true, false) => query.push(&format!(" AND ({extra})")),
            (false, true) => query.bind(" AND kind=ANY(?::text[])", self.kinds.clone()),
            (true, true) => {}
        }
        Ok(())
    }
}

/// Item events of one board, project or item, newest first, for the
/// requested groups (all with none). A hosted reader must be in the board
/// or see the item.
pub(in crate::store) fn activity(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (mut query, scan, scans): (ActivityQuery, Option<Scan>, Arc<Scans>),
    request: &PageRequest,
) -> Result<Page<Event>> {
    query.normalize(request).map_err(invalid)?;
    let member = scan.as_ref().map(|s| s.member);
    if let Some(member) = member {
        match query.scope {
            ActivityScope::AllBoards => {
                return Err(StoreError::Unavailable(
                    "activity filters are unavailable".into(),
                ));
            }
            ActivityScope::Board(board) => crate::store::ops::require_member(c, board, member)
                .map_err(|error| match error {
                    StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
                        StoreError::NotFound { what: "board" }
                    }
                    error => error,
                })?,
            ActivityScope::Item(item) => {
                member_item(c, &ItemRef::Id(item), member)?;
            }
            ActivityScope::Project(project) => {
                member_item(c, &ItemRef::Id(project.into()), member)?;
            }
        }
    }
    let viewer = member.or(query.filters.viewer);
    let key = format!("activity {store:?} {member:?} {query:?}");
    if member.is_none()
        && request
            .after
            .as_ref()
            .is_some_and(|page| !page.0.starts_with(SCAN_TOKEN))
    {
        return Err(StoreError::SnapshotRequired);
    }
    let request = &scans.resolve(viewer, &key, request)?;
    let after: Option<u64> = token(request)?;
    let (since_seq, since_at) = since(c, store, query.since)?;
    let mut kinds = Vec::new();
    let mut extra = Vec::new();
    for kind in &query.kinds {
        match kind {
            ActivityKind::Handoff => {
                kinds.extend(["owner_changed", "item_claimed", "item_released"]);
            }
            ActivityKind::Status => kinds.push("item_moved"),
            ActivityKind::Edits => {
                kinds.extend(["board_updated", "item_updated", "item_board_changed"]);
            }
            ActivityKind::Comments => kinds.extend([
                "comment_added",
                "comment_edited",
                "comment_deleted",
                "comment_revisions_purged",
            ]),
            ActivityKind::Subscribers => kinds.extend([
                "member_joined",
                "member_left",
                "member_role_changed",
                "subscribers_changed",
            ]),
            ActivityKind::Attachments => kinds.extend(["attachment_added", "attachment_removed"]),
            ActivityKind::Relations
            | ActivityKind::Deps
            | ActivityKind::Waiting
            | ActivityKind::Fields
            | ActivityKind::Mentions => {}
        }
    }
    kinds.sort_unstable();
    kinds.dedup();
    // Statements name tables as `@.table`, so a path filter reads `@` alone.
    #[rustfmt::skip]
    let filters = [
        (ActivityKind::Deps, "(jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"dependencies\" || @ == \"dependents\")') \
            OR jsonb_path_exists(data::jsonb,'$.fields[*] ? (@ == \"open_deps\")'))"),
        (ActivityKind::Subscribers, "jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"subscription_level\")')"),
        (ActivityKind::Mentions, "EXISTS(SELECT 1 FROM @.mention_events me WHERE me.seq=events.seq)"),
        (ActivityKind::Waiting, "jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"waiting_on\")')"),
        (ActivityKind::Relations, "(kind='relations_changed' OR (kind IN ('item_moved','item_released') \
            AND data::jsonb->>'reason'='marked_duplicate'))"),
    ];
    for (kind, filter) in filters {
        if query.kinds.contains(&kind) {
            extra.push(filter);
        }
    }
    // Groups that match no event kind and no change filter read nothing.
    if !query.kinds.is_empty() && kinds.is_empty() && extra.is_empty() {
        let cursor = head(c, store)?;
        return Ok(Page {
            items: Vec::new(),
            next: None,
            cursor,
        });
    }
    let kinds: Vec<String> = kinds.into_iter().map(str::to_owned).collect();
    let cursor = head(c, store)?;
    let read = |c: &mut Conn<'_, '_>, bound: Option<u64>| {
        let filters = Filters {
            after: bound.or(after),
            since_seq,
            since_at,
            kinds: kinds.clone(),
            extra: extra.clone(),
            activity: query.filters.clone(),
        };
        events(
            c,
            &activity_query(&query.scope, &filters, member, request.limit)?,
            member,
        )
    };
    let (owned, issuer) = (request.clone(), issuer(scan.as_ref()));
    let finish: Finish = Arc::new(move |mut found: Vec<Event>, stopped: Option<u64>| {
        if member.is_some() {
            // A member sees no dependency count on an event card.
            for event in &mut found {
                event.body.clear_dependency_counts();
            }
        }
        let mut found = page(found, &owned, cursor, |e: &Event| e.seq.0)?;
        let position = stopped.map(|at| encode(&at)).transpose()?.map(PageToken);
        if member.is_some() {
            resume(&mut found, &issuer, (&key, position))?;
        } else if let Some(position) = found.next.take().or(position) {
            found.next = Some(scans.issue(viewer, key.clone(), position)?);
        }
        Ok(found)
    });
    scanned(c, (scan.as_ref(), request.limit), read, &finish)
}

/// The statement of one activity batch.
fn activity_query(
    scope: &ActivityScope,
    filters: &Filters,
    member: Option<AgentId>,
    limit: u32,
) -> Result<Query> {
    let limit = i64::from(limit) + 1;
    let select = format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE ");
    let mut sql = Query::new("");
    let arm = |sql: &mut Query, filter: &str, value: String| -> Result<()> {
        sql.push(&select);
        sql.bind(filter, value);
        filters.apply(sql)?;
        granted(sql, member);
        sql.bind(" ORDER BY seq DESC LIMIT ?", limit);
        Ok(())
    };
    match *scope {
        ActivityScope::AllBoards => {
            sql.push(&select);
            sql.push(
                "EXISTS(SELECT 1 FROM @.boards b WHERE b.id=events.board_id) AND (item_id IS NOT NULL OR kind IN \
                ('board_updated','member_joined','member_left','member_role_changed'))",
            );
            filters.apply(&mut sql)?;
            sql.bind(" ORDER BY seq DESC LIMIT ?", limit);
        }
        ActivityScope::Board(board) => {
            // Item events, and the board events that record who may do
            // what (membership, roles) and the board's own settings.
            let filter = "board_id=? AND (item_id IS NOT NULL OR kind IN \
                ('board_updated','member_joined','member_left','member_role_changed'))";
            arm(&mut sql, filter, board.to_string())?;
        }
        ActivityScope::Item(item) => {
            let filter = format!("item_id=?{NO_DEPARTURE}");
            arm(&mut sql, &filter, item.to_string())?;
        }
        ActivityScope::Project(project) => {
            for (index, column) in ["project_id", "from_project_id"].into_iter().enumerate() {
                sql.push(if index == 0 { "(" } else { ") UNION (" });
                let filter = format!("{column}=? AND item_id IS NOT NULL");
                arm(&mut sql, &filter, project.to_string())?;
            }
            sql.bind(") ORDER BY seq DESC LIMIT ?", limit);
        }
    }
    Ok(sql)
}

/// Candidate window size for the two-phase hosted activity scan.
const CANDIDATE_WINDOW: i64 = 1024;

/// Phase-1 query: returns up to `CANDIDATE_WINDOW` seqs for the given
/// scope, bounded by `after` and `since_seq`. No activity filter;
/// the caller applies those in phase 2.
fn pg_candidate_query(
    scope: &ActivityScope,
    member: AgentId,
    since_seq: u64,
    after: Option<u64>,
) -> Result<Query> {
    let mut q = Query::new("");
    match scope {
        ActivityScope::AllBoards => {
            q.push(
                "SELECT DISTINCT esb.seq FROM @.board_members bm \
                 JOIN @.event_scope_boards esb ON esb.board_id=bm.board_id \
                 JOIN @.events ev ON ev.seq=esb.seq WHERE bm.agent_id=",
            );
            q.bind("?", member.to_string());
            q.push(
                " AND ev.kind<>'owner_activity' \
                 AND (ev.item_id IS NOT NULL OR ev.kind IN \
                 ('board_updated','member_joined',\
                 'member_left','member_role_changed'))",
            );
            if let Some(pos) = after {
                q.bind(" AND esb.seq<?", integer(pos)?);
            }
            if since_seq > 0 {
                q.bind(" AND esb.seq>?", integer(since_seq)?);
            }
            q.bind(" ORDER BY esb.seq DESC LIMIT ?", CANDIDATE_WINDOW);
            return Ok(q);
        }
        ActivityScope::Board(board) => {
            q.push("SELECT seq FROM @.events WHERE board_id=");
            q.bind("?", board.to_string());
            q.push(
                " AND (item_id IS NOT NULL OR kind IN \
                 ('board_updated','member_joined',\
                 'member_left','member_role_changed'))",
            );
            if let Some(pos) = after {
                q.bind(" AND seq<?", integer(pos)?);
            }
            if since_seq > 0 {
                q.bind(" AND seq>?", integer(since_seq)?);
            }
        }
        ActivityScope::Item(item) => {
            q.push("SELECT seq FROM @.events WHERE item_id=");
            q.bind("?", item.to_string());
            q.push(NO_DEPARTURE);
            q.bind(
                " AND EXISTS(SELECT 1 FROM @.event_scope_boards esb \
                 JOIN @.board_members bm ON bm.board_id=esb.board_id \
                 AND bm.agent_id=? WHERE esb.seq=events.seq)",
                member.to_string(),
            );
            if let Some(pos) = after {
                q.bind(" AND seq<?", integer(pos)?);
            }
            if since_seq > 0 {
                q.bind(" AND seq>?", integer(since_seq)?);
            }
        }
        ActivityScope::Project(project) => {
            q.push("(SELECT seq FROM @.events WHERE project_id=");
            q.bind("?", project.to_string());
            q.push(" AND item_id IS NOT NULL");
            q.bind(
                " AND EXISTS(SELECT 1 FROM @.event_scope_boards esb \
                 JOIN @.board_members bm ON bm.board_id=esb.board_id \
                 AND bm.agent_id=? WHERE esb.seq=events.seq)",
                member.to_string(),
            );
            if let Some(pos) = after {
                q.bind(" AND seq<?", integer(pos)?);
            }
            if since_seq > 0 {
                q.bind(" AND seq>?", integer(since_seq)?);
            }
            q.bind(
                " ORDER BY seq DESC LIMIT ?) UNION (SELECT seq FROM @.events \
                   WHERE from_project_id=",
                CANDIDATE_WINDOW,
            );
            q.bind("?", project.to_string());
            q.push(" AND item_id IS NOT NULL");
            q.bind(
                " AND EXISTS(SELECT 1 FROM @.event_scope_boards esb \
                 JOIN @.board_members bm ON bm.board_id=esb.board_id \
                 AND bm.agent_id=? WHERE esb.seq=events.seq)",
                member.to_string(),
            );
            if let Some(pos) = after {
                q.bind(" AND seq<?", integer(pos)?);
            }
            if since_seq > 0 {
                q.bind(" AND seq>?", integer(since_seq)?);
            }
            q.bind(" ORDER BY seq DESC LIMIT ?", CANDIDATE_WINDOW);
            q.push(&format!(") ORDER BY seq DESC LIMIT {CANDIDATE_WINDOW}"));
            return Ok(q);
        }
    }
    q.bind(" ORDER BY seq DESC LIMIT ?", CANDIDATE_WINDOW);
    Ok(q)
}

/// Phase-2 query: loads event rows for the given `seqs` with
/// activity filters applied but no seq bounds (those were in phase 1).
fn pg_events_for_seqs(scope: &ActivityScope, filters: &Filters, seqs: Vec<i64>) -> Result<Query> {
    let select = format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE ");
    let mut q = Query::new(&select);
    match scope {
        ActivityScope::AllBoards => {
            q.push(
                "(item_id IS NOT NULL OR kind IN \
                 ('board_updated','member_joined',\
                 'member_left','member_role_changed'))",
            );
        }
        ActivityScope::Board(board) => {
            q.bind("board_id=?", board.to_string());
            q.push(
                " AND (item_id IS NOT NULL OR kind IN \
                 ('board_updated','member_joined',\
                 'member_left','member_role_changed'))",
            );
        }
        ActivityScope::Item(item) => {
            q.bind("item_id=?", item.to_string());
            q.push(NO_DEPARTURE);
        }
        ActivityScope::Project(project) => {
            q.bind("(project_id=?", project.to_string());
            q.bind(" OR from_project_id=?)", project.to_string());
            q.push(" AND item_id IS NOT NULL");
        }
    }
    let f = Filters {
        after: None,
        since_seq: 0,
        since_at: filters.since_at,
        kinds: filters.kinds.clone(),
        extra: filters.extra.clone(),
        activity: filters.activity.clone(),
    };
    f.apply(&mut q)?;
    q.bind(" AND seq=ANY(?::int8[])", seqs);
    q.push(" ORDER BY seq DESC");
    Ok(q)
}

/// Two-phase candidate-window scan for all hosted activity scopes.
/// Phase 1 reads `CANDIDATE_WINDOW` seqs from the event index (no
/// grant filter). Phase 2 loads event rows for those exact seqs with
/// activity filters. Per-row grant checks run in Rust. The window
/// advances on every iteration so a dense withheld range does not
/// stall the scan. Returns the kept events and a stop position (the
/// seq to resume from, when a deadline ended the scan early).
fn pg_hosted_scan(
    c: &mut Conn<'_, '_>,
    limit: u32,
    member: AgentId,
    scope: &ActivityScope,
    filters: &Filters,
    scan: &Scan,
) -> Result<(Vec<Event>, Option<u64>)> {
    let want = usize::try_from(limit).map_err(invalid)? + 1;
    let mut grants = super::relations::Grants::new(member);
    let mut kept: Vec<Event> = Vec::new();
    let mut position: Option<u64> = filters.after;
    let mut examined: Option<u64> = None;
    let result: Result<Option<u64>> = (|| {
        loop {
            let left = scan
                .stop
                .saturating_duration_since(Instant::now())
                .as_millis();
            if examined.is_some() {
                if left == 0 {
                    return Ok(examined);
                }
                scan.done.lock().map_err(invalid)?.found = Some((kept.clone(), examined));
            }
            let timeout_ms = left.max(1);
            let limit_sql = format!("SET LOCAL statement_timeout = {timeout_ms}");
            let _ = match c.exec(&limit_sql, &[]) {
                Err(e) if examined.is_some() && ended(&e) => return Ok(examined),
                r => r?,
            };
            // Phase 1: candidate seqs.
            let cand_q = pg_candidate_query(scope, member, filters.since_seq, position)?;
            let cand_rows = match cand_q.rows(c) {
                Err(e) if examined.is_some() && ended(&e) => return Ok(examined),
                r => r?,
            };
            let cand_seqs: Vec<i64> = cand_rows
                .iter()
                .map(|r| col::<i64>(r, 0))
                .collect::<Result<_>>()?;
            let candidates_len = cand_seqs.len();
            if candidates_len == 0 {
                return Ok(None);
            }
            let min_cand =
                u64::try_from(cand_seqs.iter().copied().min().unwrap_or(0)).map_err(invalid)?;
            // Phase 2: load events for those seqs + activity filters.
            let evt_q = pg_events_for_seqs(scope, filters, cand_seqs)?;
            let batch = match events(c, &evt_q, Some(member)) {
                Err(e) if examined.is_some() && ended(&e) => return Ok(examined),
                r => r?,
            };
            // Load grants for the boards named in the batch.
            let boards: Vec<_> = batch.iter().flat_map(Event::board_scope).collect();
            match grants.load(c, &boards) {
                Err(e) if examined.is_some() && ended(&e) => return Ok(examined),
                r => r?,
            }
            // Per-row grant check.
            for event in batch {
                if examined.is_some() && Instant::now() >= scan.stop {
                    return Ok(examined);
                }
                let seq = event.seq.0;
                if grants.all(c, &event.board_scope())? {
                    kept.push(event);
                    if kept.len() >= want {
                        return Ok(None);
                    }
                }
                examined = Some(seq);
            }
            examined = Some(min_cand);
            position = Some(min_cand);
            if candidates_len < usize::try_from(CANDIDATE_WINDOW).map_err(invalid)? {
                return Ok(None);
            }
        }
    })();
    let stopped = match result {
        Err(e) if examined.is_some() && ended(&e) => examined,
        Err(e) => return Err(e),
        Ok(stopped) => stopped,
    };
    scan.done.lock().map_err(invalid)?.found = Some((kept.clone(), stopped));
    Ok((kept, stopped))
}

/// Grant-first event predicate: ESB rows exist for a granted board,
/// and no ESB row maps to an ungranted board.
fn grant_first(query: &mut Query, member: AgentId) {
    query.bind(
        " AND EXISTS(SELECT 1 FROM @.event_scope_boards esb \
         WHERE esb.seq=events.seq AND esb.board_id IN \
         (SELECT board_id FROM @.board_members WHERE agent_id=?))",
        member.to_string(),
    );
    query.bind(
        " AND NOT EXISTS(SELECT 1 FROM @.event_scope_boards esb \
         WHERE esb.seq=events.seq AND esb.board_id NOT IN \
         (SELECT board_id FROM @.board_members WHERE agent_id=?))",
        member.to_string(),
    );
}

/// The statement that reads the newest visible head event for a hosted
/// activity scope (`Board`, `Item`, or `Project`).
fn activity_hosted_head_query(
    scope: &ActivityScope,
    filters: &Filters,
    member: AgentId,
) -> Result<Query> {
    let limit = 1_i64;
    let select = format!("SELECT {EVENT_COLUMNS} FROM @.events WHERE ");
    let mut sql = Query::new("");
    let arm = |sql: &mut Query, filter: &str, value: String| -> Result<()> {
        sql.push(&select);
        sql.bind(filter, value);
        filters.apply(sql)?;
        grant_first(sql, member);
        sql.bind(" ORDER BY seq DESC LIMIT ?", limit);
        Ok(())
    };
    match *scope {
        ActivityScope::AllBoards => unreachable!("AllBoards head uses lateral ESB query"),
        ActivityScope::Board(board) => {
            let filter = "board_id=? AND (item_id IS NOT NULL OR kind IN \
                ('board_updated','member_joined',\
                'member_left','member_role_changed'))";
            arm(&mut sql, filter, board.to_string())?;
        }
        ActivityScope::Item(item) => {
            let filter = format!("item_id=?{NO_DEPARTURE}");
            arm(&mut sql, &filter, item.to_string())?;
        }
        ActivityScope::Project(project) => {
            for (index, column) in ["project_id", "from_project_id"].into_iter().enumerate() {
                sql.push(if index == 0 { "(" } else { ") UNION (" });
                let filter = format!("{column}=? AND item_id IS NOT NULL");
                arm(&mut sql, &filter, project.to_string())?;
            }
            sql.bind(") ORDER BY seq DESC LIMIT ?", limit);
        }
    }
    Ok(sql)
}

/// Returns a deterministic sentinel that matches no stored agent.
fn nil_agent_id() -> Result<AgentId> {
    "agt_00000000000000000000000000".parse().map_err(invalid)
}

/// Reads hosted member activity with grant-first event filtering.
/// Resolves source, filter boards and filter projects inside the
/// page transaction.
pub(in crate::store) fn activity_hosted(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (request, scan, scans): (HostedActivityRequest, Scan, Arc<Scans>),
    page_req: &PageRequest,
) -> Result<Page<Event>> {
    let member = scan.member;
    // Resolve source in-tx with shared-board check.
    // An agent that shares no board with the member maps to a
    // deterministic sentinel that matches no stored event.
    let source: Option<AgentId> = match &request.source {
        None => None,
        Some(src) => {
            let resolved: Option<AgentId> = match src {
                board_core::AgentLookup::Id(id) => {
                    let id_s = id.to_string();
                    let m_s = member.to_string();
                    let row = c.opt(
                        "SELECT 1 \
                         WHERE $1::pg_catalog.text=$2::pg_catalog.text \
                         OR EXISTS(\
                         SELECT 1 FROM @.board_members bm1 \
                         JOIN @.board_members bm2 \
                         ON bm1.board_id=bm2.board_id \
                         WHERE bm1.agent_id=$2 \
                         AND bm2.agent_id=$1)",
                        &[&id_s, &m_s],
                    )?;
                    row.map(|_| *id)
                }
                board_core::AgentLookup::Name(name) => {
                    let m_s = member.to_string();
                    let row = c.opt(
                        "SELECT a.id FROM @.agents a \
                         WHERE lower(a.name)=lower($1) \
                         AND (a.id=$2 \
                         OR EXISTS(\
                         SELECT 1 FROM @.board_members bm1 \
                         JOIN @.board_members bm2 \
                         ON bm1.board_id=bm2.board_id \
                         WHERE bm1.agent_id=$2 \
                         AND bm2.agent_id=a.id))",
                        &[&name.as_str(), &m_s],
                    )?;
                    match row {
                        Some(r) => Some(col::<&str>(&r, 0)?.parse().map_err(invalid)?),
                        None => None,
                    }
                }
            };
            Some(match resolved {
                Some(id) => id,
                None => nil_agent_id()?,
            })
        }
    };

    // Resolve filter boards in-tx: single query joined with
    // board_members so ungranted refs return NotFound.
    let filter_boards: Option<Vec<BoardId>> = request
        .filter_boards
        .as_deref()
        .map(|refs| -> Result<Vec<BoardId>> {
            if refs.is_empty() {
                return Ok(Vec::new());
            }
            let mut id_strs: Vec<String> = Vec::new();
            let mut slug_strs: Vec<String> = Vec::new();
            for r in refs {
                match r {
                    BoardRef::Id(id) => {
                        id_strs.push(id.to_string());
                    }
                    BoardRef::Slug(s) => {
                        slug_strs.push(s.to_string());
                    }
                }
            }
            let mut q = Query::new(
                "SELECT b.id,b.slug FROM @.boards b \
                 JOIN @.board_members bm \
                 ON bm.board_id=b.id AND bm.agent_id=",
            );
            q.bind("?", member.to_string());
            q.push(" WHERE (");
            let mut first = true;
            for s in &id_strs {
                if !first {
                    q.push(" OR ");
                }
                q.bind("b.id=?", s.clone());
                first = false;
            }
            for s in &slug_strs {
                if !first {
                    q.push(" OR ");
                }
                q.bind("lower(b.slug)=lower(?)", s.clone());
                first = false;
            }
            q.push(")");
            if !slug_strs.is_empty() {
                // Return ba.slug so slug_map keys on the alias slug.
                q.push(
                    " UNION ALL SELECT b.id,ba.slug \
                     FROM @.board_aliases ba \
                     JOIN @.boards b ON b.id=ba.board_id \
                     JOIN @.board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=",
                );
                q.bind("?", member.to_string());
                q.push(" WHERE (");
                let mut alias_first = true;
                for s in &slug_strs {
                    if !alias_first {
                        q.push(" OR ");
                    }
                    q.bind("lower(ba.slug)=lower(?)", s.clone());
                    alias_first = false;
                }
                q.push(")");
            }
            let rows = q.rows(c)?;
            let mut id_map: HashMap<String, BoardId> = HashMap::new();
            let mut slug_map: HashMap<String, BoardId> = HashMap::new();
            for row in &rows {
                let raw_id: &str = col(row, 0)?;
                let slug: &str = col(row, 1)?;
                let bid = raw_id.parse::<BoardId>().map_err(invalid)?;
                id_map.insert(raw_id.to_owned(), bid);
                slug_map.entry(slug.to_ascii_lowercase()).or_insert(bid);
            }
            refs.iter()
                .map(|r| match r {
                    BoardRef::Id(id) => id_map
                        .get(&id.to_string())
                        .copied()
                        .ok_or(StoreError::NotFound { what: "board" }),
                    BoardRef::Slug(s) => slug_map
                        .get(&s.as_str().to_ascii_lowercase())
                        .copied()
                        .ok_or(StoreError::NotFound { what: "board" }),
                })
                .collect()
        })
        .transpose()?;

    // Resolve filter projects in-tx with membership check.
    // A Task ref returns Invalid; an ungranted ref returns NotFound.
    let filter_projects: Option<Vec<ProjectId>> = request
        .filter_projects
        .as_deref()
        .map(|refs| -> Result<Vec<ProjectId>> {
            if refs.is_empty() {
                return Ok(Vec::new());
            }
            let mut result = Vec::with_capacity(refs.len());
            // Batch Project ID lookups, resolve Number/Key per ref.
            let mut proj_ids: Vec<ProjectId> = Vec::new();
            for r in refs {
                if let ItemRef::Id(ItemId::Task(_)) = r {
                    return Err(StoreError::Invalid(
                        "expected a project item reference".to_owned(),
                    ));
                }
                if let ItemRef::Id(ItemId::Project(pid)) = r {
                    proj_ids.push(*pid);
                }
            }
            // Batch-query granted project items.
            let granted: std::collections::HashSet<ProjectId> = if proj_ids.is_empty() {
                std::collections::HashSet::new()
            } else {
                let mut q = Query::new(
                    "SELECT i.id FROM @.items i \
                         JOIN @.board_members bm \
                         ON bm.board_id=i.board_id \
                         AND bm.agent_id=",
                );
                q.bind("?", member.to_string());
                q.push(" WHERE i.kind='project' AND (");
                let mut first = true;
                for pid in &proj_ids {
                    if !first {
                        q.push(" OR ");
                    }
                    q.bind("i.id=?", pid.to_string());
                    first = false;
                }
                q.push(")");
                q.rows(c)?
                    .iter()
                    .map(|r| col::<&str>(r, 0)?.parse::<ProjectId>().map_err(invalid))
                    .collect::<Result<_>>()?
            };
            // Batch Number refs: items directly + moved aliases.
            let mut num_refs: Vec<(usize, &BoardRef, u64)> = Vec::new();
            let mut key_refs: Vec<(usize, &BoardRef, &ItemKey)> = Vec::new();
            for (i, r) in refs.iter().enumerate() {
                match r {
                    ItemRef::Number(b, n) => {
                        num_refs.push((i, b, *n));
                    }
                    ItemRef::Key(b, k) => {
                        key_refs.push((i, b, k));
                    }
                    ItemRef::Id(_) => {}
                }
            }
            // Resolve board slugs (including board_aliases) in one query
            // joined with board_members so ungranted slugs return NotFound.
            let mut slug_to_bid: HashMap<String, String> = HashMap::new();
            let proj_slugs: Vec<String> = num_refs
                .iter()
                .map(|(_, b, _)| *b)
                .chain(key_refs.iter().map(|(_, b, _)| *b))
                .filter_map(|b| match b {
                    BoardRef::Slug(s) => Some(s.to_string()),
                    BoardRef::Id(_) => None,
                })
                .collect();
            if !proj_slugs.is_empty() {
                let mut qs = Query::new(
                    "SELECT b.id,b.slug FROM @.boards b \
                     JOIN @.board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=",
                );
                qs.bind("?", member.to_string());
                qs.push(" WHERE (");
                for (idx, s) in proj_slugs.iter().enumerate() {
                    if idx > 0 {
                        qs.push(" OR ");
                    }
                    qs.bind("lower(b.slug)=lower(?)", s.clone());
                }
                qs.push(
                    ") UNION ALL SELECT b.id,ba.slug \
                     FROM @.board_aliases ba \
                     JOIN @.boards b ON b.id=ba.board_id \
                     JOIN @.board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=",
                );
                qs.bind("?", member.to_string());
                qs.push(" WHERE (");
                for (idx, s) in proj_slugs.iter().enumerate() {
                    if idx > 0 {
                        qs.push(" OR ");
                    }
                    qs.bind("lower(ba.slug)=lower(?)", s.clone());
                }
                qs.push(")");
                for row in &qs.rows(c)? {
                    let bid: &str = col(row, 0)?;
                    let slug: &str = col(row, 1)?;
                    let _ = bid.parse::<BoardId>().map_err(invalid)?;
                    slug_to_bid
                        .entry(slug.to_ascii_lowercase())
                        .or_insert_with(|| bid.to_owned());
                }
            }
            let resolve_bid = |board: &BoardRef| -> Result<String> {
                match board {
                    BoardRef::Id(id) => Ok(id.to_string()),
                    BoardRef::Slug(s) => slug_to_bid
                        .get(&s.as_str().to_ascii_lowercase())
                        .cloned()
                        .ok_or(StoreError::NotFound { what: "item" }),
                }
            };
            let mut num_bid: HashMap<(String, i64), ItemId> = HashMap::new();
            if !num_refs.is_empty() {
                // Direct items query.
                let mut qd = Query::new(
                    "SELECT i.id,b.id,i.number \
                     FROM @.items i \
                     JOIN @.boards b ON b.id=i.board_id \
                     JOIN @.board_members bm \
                     ON bm.board_id=i.board_id AND bm.agent_id=",
                );
                qd.bind("?", member.to_string());
                qd.push(" WHERE (");
                // Alias items query.
                let mut qa = Query::new(
                    "SELECT i2.id,b.id,a.number \
                     FROM @.item_aliases a \
                     JOIN @.boards b ON b.id=a.board_id \
                     JOIN @.items i2 ON i2.id=a.item_id \
                     JOIN @.board_members bm_a \
                     ON bm_a.board_id=a.board_id AND bm_a.agent_id=",
                );
                qa.bind("?", member.to_string());
                qa.push(
                    " JOIN @.board_members bm_i \
                     ON bm_i.board_id=i2.board_id AND bm_i.agent_id=",
                );
                qa.bind("?", member.to_string());
                qa.push(" WHERE (");
                let mut first = true;
                for (_, board, num) in &num_refs {
                    if !first {
                        qd.push(" OR ");
                        qa.push(" OR ");
                    }
                    let n =
                        i64::try_from(*num).map_err(|_| StoreError::NotFound { what: "item" })?;
                    let bid = resolve_bid(board)?;
                    qd.bind("b.id=?", bid.clone());
                    qd.bind(" AND i.number=?", n);
                    qa.bind("b.id=?", bid);
                    qa.bind(" AND a.number=?", n);
                    first = false;
                }
                qd.push(")");
                qa.push(")");
                for row in qd.rows(c)?.iter().chain(qa.rows(c)?.iter()) {
                    let raw: &str = col(row, 0)?;
                    let bid: &str = col(row, 1)?;
                    let n: i64 = col(row, 2)?;
                    let iid = raw.parse::<ItemId>().map_err(invalid)?;
                    num_bid.insert((bid.to_owned(), n), iid);
                }
            }
            let mut key_bid: HashMap<(String, String), ItemId> = HashMap::new();
            if !key_refs.is_empty() {
                let mut qd = Query::new(
                    "SELECT i.id,b.id,i.key \
                     FROM @.items i \
                     JOIN @.boards b ON b.id=i.board_id \
                     JOIN @.board_members bm \
                     ON bm.board_id=i.board_id AND bm.agent_id=",
                );
                qd.bind("?", member.to_string());
                qd.push(" WHERE (");
                let mut qa = Query::new(
                    "SELECT i2.id,b.id,a.key \
                     FROM @.item_key_aliases a \
                     JOIN @.boards b ON b.id=a.board_id \
                     JOIN @.items i2 ON i2.id=a.item_id \
                     JOIN @.board_members bm_a \
                     ON bm_a.board_id=a.board_id AND bm_a.agent_id=",
                );
                qa.bind("?", member.to_string());
                qa.push(
                    " JOIN @.board_members bm_i \
                     ON bm_i.board_id=i2.board_id AND bm_i.agent_id=",
                );
                qa.bind("?", member.to_string());
                qa.push(" WHERE (");
                let mut first = true;
                for (_, board, key) in &key_refs {
                    if !first {
                        qd.push(" OR ");
                        qa.push(" OR ");
                    }
                    let ks = key.as_str().to_owned();
                    let bid = resolve_bid(board)?;
                    qd.bind("b.id=?", bid.clone());
                    qd.bind(" AND i.key=?", ks.clone());
                    qa.bind("b.id=?", bid);
                    qa.bind(" AND a.key=?", ks);
                    first = false;
                }
                qd.push(")");
                qa.push(")");
                for row in qd.rows(c)?.iter().chain(qa.rows(c)?.iter()) {
                    let raw: &str = col(row, 0)?;
                    let bid: &str = col(row, 1)?;
                    let k: &str = col(row, 2)?;
                    let iid = raw.parse::<ItemId>().map_err(invalid)?;
                    key_bid.insert((bid.to_owned(), k.to_owned()), iid);
                }
            }
            // Build result in original ref order.
            for r in refs {
                match r {
                    ItemRef::Id(ItemId::Project(pid)) => {
                        if granted.contains(pid) {
                            result.push(*pid);
                        } else {
                            return Err(StoreError::NotFound { what: "item" });
                        }
                    }
                    ItemRef::Id(ItemId::Task(_)) => unreachable!(),
                    ItemRef::Number(board, num) => {
                        let n = i64::try_from(*num)
                            .map_err(|_| StoreError::NotFound { what: "item" })?;
                        let bid = resolve_bid(board)?;
                        let iid = num_bid
                            .get(&(bid, n))
                            .copied()
                            .ok_or(StoreError::NotFound { what: "item" })?;
                        match iid {
                            ItemId::Project(pid) => result.push(pid),
                            ItemId::Task(_) => {
                                return Err(StoreError::Invalid(
                                    "expected a project item \
                                     reference"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    ItemRef::Key(board, key) => {
                        let k = key.as_str().to_owned();
                        let bid = resolve_bid(board)?;
                        let iid = key_bid
                            .get(&(bid, k))
                            .copied()
                            .ok_or(StoreError::NotFound { what: "item" })?;
                        match iid {
                            ItemId::Project(pid) => result.push(pid),
                            ItemId::Task(_) => {
                                return Err(StoreError::Invalid(
                                    "expected a project item \
                                     reference"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
            }
            Ok(result)
        })
        .transpose()?;

    let mut query = ActivityQuery {
        scope: request.scope,
        kinds: request.kinds,
        since: request.since,
        filters: board_core::ActivityFilters {
            viewer: request.viewer,
            source,
            boards: filter_boards,
            projects: filter_projects,
        },
    };
    query.normalize(page_req).map_err(invalid)?;

    match query.scope {
        ActivityScope::AllBoards => {}
        ActivityScope::Board(board) => crate::store::ops::require_member(c, board, member)
            .map_err(|error| match error {
                StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
                    StoreError::NotFound { what: "board" }
                }
                error => error,
            })?,
        ActivityScope::Item(item) => {
            member_item(c, &ItemRef::Id(item), member)?;
        }
        ActivityScope::Project(project) => {
            member_item(c, &ItemRef::Id(project.into()), member)?;
        }
    }

    let viewer = Some(member).or(query.filters.viewer);
    let key = format!("activity_hosted {store:?} {member:?} {query:?}");
    let request_resolved = scans.resolve(viewer, &key, page_req)?;
    let after: Option<u64> = token(&request_resolved)?;
    let (since_seq, since_at) = since(c, store, query.since)?;

    let mut kinds = Vec::new();
    let mut extra = Vec::new();
    for kind in &query.kinds {
        match kind {
            ActivityKind::Handoff => {
                kinds.extend(["owner_changed", "item_claimed", "item_released"]);
            }
            ActivityKind::Status => kinds.push("item_moved"),
            ActivityKind::Edits => {
                kinds.extend(["board_updated", "item_updated", "item_board_changed"]);
            }
            ActivityKind::Comments => kinds.extend([
                "comment_added",
                "comment_edited",
                "comment_deleted",
                "comment_revisions_purged",
            ]),
            ActivityKind::Subscribers => kinds.extend([
                "member_joined",
                "member_left",
                "member_role_changed",
                "subscribers_changed",
            ]),
            ActivityKind::Attachments => kinds.extend(["attachment_added", "attachment_removed"]),
            ActivityKind::Relations
            | ActivityKind::Deps
            | ActivityKind::Waiting
            | ActivityKind::Fields
            | ActivityKind::Mentions => {}
        }
    }
    kinds.sort_unstable();
    kinds.dedup();
    #[rustfmt::skip]
    let filters = [
        (ActivityKind::Deps, "(jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"dependencies\" || @ == \"dependents\")') \
            OR jsonb_path_exists(data::jsonb,'$.fields[*] ? (@ == \"open_deps\")'))"),
        (ActivityKind::Subscribers, "jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"subscription_level\")')"),
        (ActivityKind::Mentions, "EXISTS(SELECT 1 FROM @.mention_events me WHERE me.seq=events.seq)"),
        (ActivityKind::Waiting, "jsonb_path_exists(data::jsonb,'$.changes[*].field ? (@ == \"waiting_on\")')"),
        (ActivityKind::Relations, "(kind='relations_changed' OR (kind IN ('item_moved','item_released') \
            AND data::jsonb->>'reason'='marked_duplicate'))"),
    ];
    for (kind, filter) in filters {
        if query.kinds.contains(&kind) {
            extra.push(filter);
        }
    }
    let kinds: Vec<String> = kinds.into_iter().map(str::to_owned).collect();
    let activity_filters = query.filters.clone();
    let scope = query.scope;
    let limit = page_req.limit;
    // Bound the readable-head query under the scan deadline too.
    let head_ms = scan
        .stop
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(1);
    c.exec(&format!("SET LOCAL statement_timeout = {head_ms}"), &[])?;
    // Compute the readable head before the scan so the cursor stays
    // monotonic across pages and on empty polls.
    let head = if scope == ActivityScope::AllBoards {
        // Per-board bounded head: for each of the member's boards,
        // find the highest fully-visible seq via the ESB index.
        let select = format!(
            "SELECT {EVENT_COLUMNS} FROM @.events WHERE seq=(\
             SELECT MAX(top.seq) FROM @.board_members bm \
             CROSS JOIN LATERAL (\
             SELECT esb.seq FROM @.event_scope_boards esb \
             JOIN @.events ev ON ev.seq=esb.seq \
             WHERE esb.board_id=bm.board_id \
             AND ev.kind<>'owner_activity' \
             AND (ev.item_id IS NOT NULL OR ev.kind IN \
             ('board_updated','member_joined',\
             'member_left','member_role_changed')) \
             AND NOT EXISTS(\
             SELECT 1 FROM @.event_scope_boards u \
             WHERE u.seq=esb.seq AND u.board_id NOT IN (\
             SELECT board_id FROM @.board_members WHERE agent_id="
        );
        let mut q = Query::new(&select);
        q.bind(
            "?)) ORDER BY esb.seq DESC LIMIT 1) top \
             WHERE bm.agent_id=",
            member.to_string(),
        );
        q.bind("?)", member.to_string());
        events(c, &q, Some(member))?.into_iter().next().map_or_else(
            || Cursor::start(store),
            |e| Cursor {
                store_id: store,
                seq: e.seq,
                tag: e.tag,
            },
        )
    } else {
        let head_f = Filters {
            after: None,
            since_seq: 0,
            since_at: None,
            kinds: Vec::new(),
            extra: Vec::new(),
            activity: board_core::ActivityFilters::default(),
        };
        events(
            c,
            &activity_hosted_head_query(&scope, &head_f, member)?,
            Some(member),
        )?
        .into_iter()
        .next()
        .map_or_else(
            || Cursor::start(store),
            |e| Cursor {
                store_id: store,
                seq: e.seq,
                tag: e.tag,
            },
        )
    };
    if !query.kinds.is_empty() && kinds.is_empty() && extra.is_empty() {
        return Ok(Page {
            items: Vec::new(),
            next: None,
            cursor: head,
        });
    }
    let (owned, issuer) = (request_resolved.clone(), issuer(Some(&scan)));
    let finish: Finish = Arc::new(move |mut found: Vec<Event>, stopped: Option<u64>| {
        for event in &mut found {
            event.body.clear_dependency_counts();
        }
        let mut found = page(found, &owned, head, |e: &Event| e.seq.0)?;
        let position = stopped.map(|at| encode(&at)).transpose()?.map(PageToken);
        resume(&mut found, &issuer, (&key, position))?;
        Ok(found)
    });
    let f_scan = Filters {
        after,
        since_seq,
        since_at,
        kinds: kinds.clone(),
        extra: extra.clone(),
        activity: activity_filters.clone(),
    };
    scan.done.lock().map_err(invalid)?.finish = Some(Arc::clone(&finish));
    let (found, stopped) = pg_hosted_scan(c, limit, member, &scope, &f_scan, &scan)?;
    scan.done
        .lock()
        .map_err(invalid)?
        .end(&finish, found, stopped)
}

/// The mentions of `agent` by save time, one row per source (its first
/// occurrence), keyset-paged by `(created_at, item, start)`. The page is
/// cut in the CTE, on the agent's own rows, before any join. A hosted
/// reader sees the items of the boards that it has access to.
pub(in crate::store) fn mentions_of(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (agent, member): (AgentId, Option<AgentId>),
    request: &PageRequest,
) -> Result<Page<MentionListItem>> {
    let after: Option<(i64, String, i64, String, String)> = token(request)?;
    let mut query = Query::new(
        "WITH page AS (SELECT item,source_kind,source_id,MIN(start) AS start,\
         MAX(created_at) AS created_at FROM @.mentions mentions WHERE ",
    );
    query.bind("agent=?", agent.to_string());
    if let Some(member) = member {
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.items i JOIN @.board_members m ON m.board_id=i.board_id \
             WHERE i.id=mentions.item AND m.agent_id=?)",
            member.to_string(),
        );
    }
    query.push(" GROUP BY item,source_kind,source_id");
    if let Some((at, item, start, kind, source)) = after {
        query.bind(" HAVING (MAX(created_at)<?::int8", at);
        query.bind(" OR (MAX(created_at)=?::int8", at);
        query.bind(
            " AND (item,MIN(start),source_kind,source_id)>(?::text",
            item,
        );
        query.bind(",?::int8", start);
        query.bind(",?::text", kind);
        query.bind(",?::text)))", source);
    }
    query.bind(
        " ORDER BY created_at DESC,item,start,source_kind,source_id LIMIT ?) \
         SELECT i.card,i.id,s.category,src.source_kind,src.source_id,src.start,src.created_at,a.data \
         FROM page src JOIN @.items i ON i.id=src.item JOIN @.statuses s ON s.id=i.status_id \
         LEFT JOIN @.comments c ON c.id=src.source_id AND src.source_kind='comment' \
         LEFT JOIN @.mention_sources ms ON ms.item=src.item AND ms.source_kind=src.source_kind \
         LEFT JOIN @.agents a ON a.id=COALESCE(c.author,ms.saved_by) \
         ORDER BY src.created_at DESC,src.item,src.start,src.source_kind,src.source_id",
        i64::from(request.limit) + 1,
    );
    let rows = query.rows(c)?;
    let limit = usize::try_from(request.limit).map_err(invalid)?;
    let (mut items, mut last) = (Vec::new(), None);
    for row in rows.iter().take(limit) {
        let (kind, source): (String, String) = (col(row, 3)?, col(row, 4)?);
        let (start, at): (i64, i64) = (col(row, 5)?, col(row, 6)?);
        last = Some((
            at,
            col::<String>(row, 1)?,
            start,
            kind.clone(),
            source.clone(),
        ));
        // A source that no agent saved (the local administrator) has no
        // `mentioned_by`: it is left out, and the page moves past it.
        let Some(saver) = col::<Option<&str>>(row, 7)? else {
            continue;
        };
        let mut item: ItemCard = decode(col(row, 0)?)?;
        let category = serde_json::Value::String(col(row, 2)?);
        item.status_category = Some(serde_json::from_value(category).map_err(json_error)?);
        let source = match kind.as_str() {
            "title" => MentionSource::Title,
            "description" => MentionSource::Description,
            "comment" => MentionSource::Comment {
                comment_id: source.parse::<CommentId>().map_err(invalid)?,
            },
            _ => return Err(StoreError::Internal("invalid mention source".into())),
        };
        let saver: board_core::Agent = decode(saver)?;
        items.push(MentionListItem {
            item,
            source,
            mentioned_by: AgentRef::from(&saver),
            at: Timestamp(at),
        });
    }
    if let Some(member) = member {
        let cards = items.iter_mut().map(|row| &mut row.item);
        super::relations::redact(c, cards, member)?;
    }
    let next = match last.filter(|_| rows.len() > limit) {
        Some(key) => Some(PageToken(encode(&key)?)),
        None => None,
    };
    Ok(Page {
        items,
        next,
        cursor: head(c, store)?,
    })
}
