//! Item history, activity and mention reads, as in the SQLite store: one
//! keyset-paged statement each, on the `events` and `mentions` indexes. A
//! hosted read checks the item or board for its member and keeps only
//! the events whose boards the member holds, before the limit.

use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, ActivitySince, AgentId, AgentRef, CommentId,
    Cursor, Event, ItemCard, ItemId, ItemRef, MentionListItem, MentionSource, Page, PageRequest,
    PageToken, StoreId, Timestamp,
};
use board_store::StoreError;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::VecDeque, sync::Mutex, time::Instant};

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
/// or `since` made is `Invalid`; the text holds no token content.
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

/// Keeps the events of the boards that `member` holds (see [`visible`]).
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

fn events(c: &mut Conn<'_, '_>, query: &Query) -> Result<Vec<Event>> {
    query.rows(c)?.iter().map(event).collect()
}

/// A hosted event read: its member, the store's scan positions and the
/// time at which a scan past hidden events returns what it has.
pub(in crate::store) struct Scan {
    pub(in crate::store) member: AgentId,
    pub(in crate::store) scans: std::sync::Arc<Scans>,
    pub(in crate::store) stop: Instant,
}

/// The private positions of hosted scans that stop past hidden events: a
/// bounded list of opaque tokens, each bound to its member and its read.
#[derive(Default)]
pub(in crate::store) struct Scans(Mutex<VecDeque<(PageToken, AgentId, String, PageToken)>>);

const SCAN_TOKEN: &str = "\"scan:";

impl Scans {
    /// The request that a scan token of this member and read stands for.
    fn resolve(&self, member: AgentId, read: &str, request: &PageRequest) -> Result<PageRequest> {
        let Some(token) = request
            .after
            .as_ref()
            .filter(|t| t.0.starts_with(SCAN_TOKEN))
        else {
            return Ok(request.clone());
        };
        let scans = self.0.lock().map_err(invalid)?;
        let found = scans
            .iter()
            .find(|s| s.0 == *token && s.1 == member && s.2 == read);
        let after = Some(found.ok_or(StoreError::SnapshotRequired)?.3.clone());
        Ok(PageRequest {
            after,
            ..request.clone()
        })
    }

    fn issue(&self, member: AgentId, read: String, position: PageToken) -> Result<PageToken> {
        let token = PageToken(format!("{SCAN_TOKEN}{:032x}\"", rand::random::<u128>()));
        let mut scans = self.0.lock().map_err(invalid)?;
        if scans.len() >= 1024 {
            scans.pop_front();
        }
        scans.push_back((token.clone(), member, read, position));
        Ok(token)
    }
}

/// The scan token of a page that stopped at `position`, when it did.
fn resume(
    page: &mut Page<Event>,
    scan: Option<&Scan>,
    (read, position): (String, Option<PageToken>),
) -> Result<()> {
    if let (Some(scan), Some(position)) = (scan, position) {
        page.next = Some(scan.scans.issue(scan.member, read, position)?);
    }
    Ok(())
}

/// The events of `read` (at most `limit` + 1 per batch, past an optional
/// seq bound) that a hosted member may see: the member holds every board
/// that an event names, as for a cross-board move, relation or duplicate.
/// A batch with hidden events reads the next one past it. At the scan's
/// stop time, it returns what it has and the seq of the last event that
/// it read.
fn visible(
    c: &mut Conn<'_, '_>,
    (scan, limit): (Option<&Scan>, u32),
    mut read: impl FnMut(&mut Conn<'_, '_>, Option<u64>) -> Result<Vec<Event>>,
) -> Result<(Vec<Event>, Option<u64>)> {
    let Some(scan) = scan else {
        return Ok((read(c, None)?, None));
    };
    let want = usize::try_from(limit).map_err(invalid)? + 1;
    let mut grants = super::relations::Grants::new(scan.member);
    let (mut kept, mut bound) = (Vec::new(), None);
    loop {
        let batch = read(c, bound)?;
        let more = batch.len() >= want;
        bound = batch.last().map(|e| e.seq.0);
        for event in batch {
            let scope = event.board_scope();
            let mut shown = !scope.is_empty();
            for board in scope {
                if !grants.holds(c, board)? {
                    shown = false;
                    break;
                }
            }
            if shown {
                kept.push(event);
                if kept.len() >= want {
                    return Ok((kept, None));
                }
            }
        }
        if !more {
            return Ok((kept, None));
        }
        if Instant::now() >= scan.stop {
            return Ok((kept, bound));
        }
    }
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
        events(c, &query)
    };
    let (found, stopped) = visible(c, (scan.as_ref(), request.limit), read)?;
    let position = |at: u64| {
        if newest_first {
            encode(&newest(at, NewestRead::History, item, mark))
        } else {
            encode(&at)
        }
    };
    let mut found = if newest_first {
        page(found, request, cursor, |e: &Event| {
            newest(e.seq.0, NewestRead::History, item, mark)
        })?
    } else {
        page(found, request, cursor, |e: &Event| e.seq.0)?
    };
    let position = stopped.map(position).transpose()?.map(PageToken);
    resume(&mut found, scan.as_ref(), (key, position))?;
    Ok(found)
}

/// The event kinds and change filters of an activity query.
struct Filters {
    after: Option<u64>,
    since_seq: u64,
    since_at: Option<i64>,
    kinds: Vec<String>,
    extra: Vec<&'static str>,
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
/// requested groups (all with none). A hosted reader must hold the board
/// or see the item.
pub(in crate::store) fn activity(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (mut query, scan): (ActivityQuery, Option<Scan>),
    request: &PageRequest,
) -> Result<Page<Event>> {
    let member = scan.as_ref().map(|s| s.member);
    if let Some(member) = member {
        match query.scope {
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
    query.kinds.sort_unstable_by_key(|kind| *kind as u8);
    query.kinds.dedup();
    let key = format!("activity {query:?}");
    let request = &match &scan {
        Some(scan) => scan.scans.resolve(scan.member, &key, request)?,
        None => request.clone(),
    };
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
        };
        events(
            c,
            &activity_query(&query.scope, &filters, member, request.limit)?,
        )
    };
    let (found, stopped) = visible(c, (scan.as_ref(), request.limit), read)?;
    let mut found = page(found, request, cursor, |e: &Event| e.seq.0)?;
    let position = stopped.map(|at| encode(&at)).transpose()?.map(PageToken);
    resume(&mut found, scan.as_ref(), (key, position))?;
    Ok(found)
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

/// The mentions of `agent` by save time, one row per source (its first
/// occurrence), keyset-paged by `(created_at, item, start)`. The page is
/// cut in the CTE, on the agent's own rows, before any join. A hosted
/// reader sees the items of the boards that it holds.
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
