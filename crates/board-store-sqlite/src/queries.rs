use crate::{
    Result, attachments,
    budget::{Deadline, Step},
    continuations::{Continuations, Scope},
    db,
};
use board_core::{
    ActivityKind, ActivityQuery, ActivityScope, ActivitySince, AgentId, AgentRef, Board, BoardId,
    BoardRef, BoardRole, BoardSlug, Comment, CommentId, Cursor, DescriptionRevision, Event,
    EventBody, EventTag, ItemBoard, ItemCard, ItemDetail, ItemId, ItemKind, ItemRef, ItemRelations,
    Label, LabelId, LabelRef, MentionListItem, MentionSource, Page, PageRequest, PageToken,
    RefItem, RelatedItem, ResolvedRef, Seq, StatusCategory, StatusId, StatusRef, StoreId,
    Timestamp, input::ItemQuery,
};
use board_core::{ItemSort, OwnerFilter, WaitRead, WaitState, WaitView};
use board_store::{
    BoardColumn, BoardView, BoardWithStatuses, EventFilter, EventScan, FindItemsQuery,
    FindItemsSelector, ItemSearch, Snapshot, StoreError,
};
use rusqlite::{Connection, OptionalExtension, types::Value};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

pub(crate) fn resolve_board(conn: &Connection, reference: &BoardRef) -> Result<BoardId> {
    match reference {
        BoardRef::Id(id) => {
            let _: Board = db::one(conn, "boards", id, "board")?;
            Ok(*id)
        }
        BoardRef::Slug(slug) => {
            // The current slug, else an alias, read from one snapshot so a
            // concurrent rename never makes both miss. Two layers each
            // guarantee that: this single statement, and the read
            // transaction every store read runs in (`read()`); the
            // conformance rename race fails only when both are gone.
            let value: Option<String> = conn
                .query_row(
                    "SELECT COALESCE(
                        (SELECT id FROM boards WHERE slug=?1),
                        (SELECT board_id FROM board_aliases WHERE slug=?1))",
                    [slug.as_str()],
                    |row| row.get(0),
                )
                .map_err(db::error)?;
            value
                .ok_or(StoreError::NotFound { what: "board" })?
                .parse()
                .map_err(db::invalid)
        }
    }
}
pub(crate) fn status(
    conn: &Connection,
    board: BoardId,
    kind: ItemKind,
    reference: &StatusRef,
) -> Result<StatusId> {
    let values = db::statuses(conn, board, kind)?;
    values
        .into_iter()
        .find(|s| match reference {
            StatusRef::Id(id) => s.id == *id,
            StatusRef::Name(name) => s.name.as_str().eq_ignore_ascii_case(name.as_str()),
        })
        .map(|s| s.id)
        .ok_or(StoreError::NotFound { what: "status" })
}
pub(crate) fn item(conn: &Connection, reference: &ItemRef) -> Result<ItemId> {
    item_lookup(conn, reference, None)
}

pub(crate) fn item_for_member(
    conn: &Connection,
    reference: &ItemRef,
    member: AgentId,
) -> Result<ItemId> {
    item_lookup(conn, reference, Some(member)).map_err(|error| match error {
        StoreError::Invalid(_) => StoreError::NotFound { what: "item" },
        error => hosted_target_error(error, "item"),
    })
}

pub(crate) fn hosted_item(
    conn: &Connection,
    reference: &ItemRef,
    member: AgentId,
) -> Result<ItemId> {
    crate::hosted::HostedGate::new(conn, member).item(reference)
}

pub(crate) fn hosted_board(
    conn: &Connection,
    reference: &BoardRef,
    member: AgentId,
) -> Result<BoardId> {
    resolve_board(conn, reference)
        .and_then(|board| {
            require_hosted_board(conn, board, member)?;
            Ok(board)
        })
        .map_err(|error| hosted_target_error(error, "board"))
}

pub(crate) fn require_hosted_board(
    conn: &Connection,
    board: BoardId,
    member: AgentId,
) -> Result<()> {
    db::require_board_member(conn, board, member)
        .map_err(|error| hosted_target_error(error, "board"))
}

pub(crate) fn hosted_target_error(error: StoreError, what: &'static str) -> StoreError {
    match error {
        StoreError::NotFound { .. }
        | StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what }
        }
        error => error,
    }
}

fn item_reference_board(
    conn: &Connection,
    reference: &BoardRef,
    member: Option<AgentId>,
) -> Result<BoardId> {
    let Some(member) = member else {
        return resolve_board(conn, reference);
    };
    let (sql, key) = match reference {
        BoardRef::Id(id) => (
            "SELECT b.id FROM boards b JOIN board_members m ON m.board_id=b.id AND m.agent_id=?2 WHERE b.id=?1",
            id.to_string(),
        ),
        BoardRef::Slug(slug) => (
            "SELECT COALESCE(\
             (SELECT b.id FROM boards b JOIN board_members m ON m.board_id=b.id AND m.agent_id=?2 WHERE b.slug=?1),\
             (SELECT a.board_id FROM board_aliases a JOIN board_members m ON m.board_id=a.board_id AND m.agent_id=?2 WHERE a.slug=?1))",
            slug.to_string(),
        ),
    };
    let value: Option<String> = conn
        .query_row(sql, rusqlite::params![key, member.to_string()], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db::error)?
        .flatten();
    value
        .ok_or(StoreError::NotFound { what: "board" })?
        .parse()
        .map_err(db::invalid)
}

fn item_lookup(conn: &Connection, reference: &ItemRef, member: Option<AgentId>) -> Result<ItemId> {
    if let ItemRef::Id(id) = reference {
        if member.is_none() {
            let _: ItemDetail = db::one(conn, "items", id, "item")?;
        }
        return Ok(*id);
    }
    if let ItemRef::Number(board, number) = reference {
        // The board resolves as every ref's does (`resolve_board`); the
        // number then falls back to a moved task's alias in one statement,
        // so a concurrent move can't fall between the two lookups.
        let board = item_reference_board(conn, board, member)?;
        let number = i64::try_from(*number).map_err(db::invalid)?;
        let id: Option<String> = conn
            .query_row(
                match member {
                    Some(_) => {
                        "SELECT COALESCE(\
                 (SELECT id FROM items WHERE board_id=?1 AND number=?2),\
                 (SELECT a.item_id FROM item_aliases a WHERE a.board_id=?1 AND a.number=?2 \
                  AND (?3 IS NULL OR EXISTS(\
                    SELECT 1 FROM items i JOIN board_members m ON m.board_id=i.board_id \
                    WHERE i.id=a.item_id AND m.agent_id=?3))))"
                    }
                    None => {
                        "SELECT COALESCE((SELECT id FROM items WHERE board_id=?1 AND number=?2),\
                 (SELECT item_id FROM item_aliases WHERE board_id=?1 AND number=?2))"
                    }
                },
                &rusqlite::params![
                    board.to_string(),
                    number,
                    member.as_ref().map(ToString::to_string)
                ][..2 + usize::from(member.is_some())],
                |row| row.get(0),
            )
            .map_err(db::error)?;
        return id
            .ok_or(StoreError::NotFound { what: "item" })?
            .parse()
            .map_err(db::invalid);
    }
    if let ItemRef::Key(board, key) = reference {
        let board = item_reference_board(conn, board, member)?;
        let id: Option<String> = conn
            .query_row(
                match member {
                    Some(_) => {
                        "SELECT COALESCE(\
                 (SELECT id FROM items WHERE board_id=?1 AND key=?2),\
                 (SELECT a.item_id FROM item_key_aliases a WHERE a.board_id=?1 AND a.key=?2 \
                  AND (?3 IS NULL OR EXISTS(\
                    SELECT 1 FROM items i JOIN board_members m ON m.board_id=i.board_id \
                    WHERE i.id=a.item_id AND m.agent_id=?3))))"
                    }
                    None => {
                        "SELECT COALESCE((SELECT id FROM items WHERE board_id=?1 AND key=?2),\
                 (SELECT item_id FROM item_key_aliases WHERE board_id=?1 AND key=?2))"
                    }
                },
                &rusqlite::params![
                    board.to_string(),
                    key.as_str(),
                    member.as_ref().map(ToString::to_string)
                ][..2 + usize::from(member.is_some())],
                |row| row.get(0),
            )
            .map_err(db::error)?;
        return id
            .ok_or(StoreError::NotFound { what: "item" })?
            .parse()
            .map_err(db::invalid);
    }
    Err(StoreError::Internal(
        "item reference resolution was skipped".into(),
    ))
}

/// `Store::resolve_items`: every reference resolves in the caller's one read
/// transaction, so the batch reads one snapshot. When `member` is `Some`,
/// both the referenced board (for `<board>#<number>`, `<board>/<key>`, former
/// slugs and moved-item aliases) and the item's current board must grant
/// membership to `member`. Unreadable, missing, deleted and unparsable
/// references are left out with no error.
pub(crate) fn resolve_items(
    conn: &Connection,
    store: StoreId,
    refs: &[String],
    member: Option<AgentId>,
    #[cfg(feature = "test-support")] mut probe: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<Snapshot<Vec<ResolvedRef>>> {
    if refs.is_empty() || refs.len() > board_core::limits::MAX_RESOLVE_REFS {
        return Err(StoreError::Invalid(format!(
            "resolve_items takes 1 to {} references",
            board_core::limits::MAX_RESOLVE_REFS
        )));
    }
    let mut seen = HashSet::with_capacity(refs.len());
    let mut items = Vec::with_capacity(refs.len());
    for raw in refs {
        #[cfg(feature = "test-support")]
        if !seen.is_empty()
            && let Some(fire) = probe.take()
        {
            fire();
        }
        if !seen.insert(raw.as_str()) {
            continue;
        }
        // An unparsable reference, or one whose number no row can hold, is
        // left out like an unknown one.
        let reference = match raw.parse::<ItemRef>() {
            Ok(ItemRef::Number(_, number)) if i64::try_from(number).is_err() => continue,
            Ok(reference) => reference,
            Err(_) => continue,
        };
        let id = match reference {
            ItemRef::Id(id) => id,
            other => {
                let resolved = match member {
                    Some(member) => item_for_member(conn, &other, member),
                    None => item(conn, &other),
                };
                match resolved {
                    Ok(id) => id,
                    Err(StoreError::NotFound { .. }) => continue,
                    Err(error) => return Err(error),
                }
            }
        };
        if let Some(found) = ref_item(conn, id, member)? {
            items.push(ResolvedRef {
                reference: raw.clone(),
                item: found,
            });
        }
    }
    Ok(Snapshot {
        value: items,
        cursor: db::head(conn, store)?,
    })
}

/// The display data of a live item, or `None` when no item has `id` or
/// `member` does not belong to the item's current board.
fn ref_item(conn: &Connection, id: ItemId, member: Option<AgentId>) -> Result<Option<RefItem>> {
    let row = conn
        .query_row(
            "SELECT i.board_id,b.slug,i.number,i.kind,i.title,s.category,
                    json_object('icon',json_extract(i.card,'$.icon'),'color',json_extract(i.card,'$.color')), \
                    json_quote(s.role) \
             FROM items i \
             JOIN statuses s ON s.id=i.status_id \
             JOIN boards b ON b.id=i.board_id \
             WHERE i.id=?1 \
               AND (?2 IS NULL OR EXISTS(\
                 SELECT 1 FROM board_members m WHERE m.board_id=i.board_id AND m.agent_id=?2))",
            rusqlite::params![id.to_string(), member.as_ref().map(ToString::to_string)],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            },
        )
        .optional()
        .map_err(db::error)?;
    let Some((board_id, slug, number, kind, title, category, appearance, role)) = row else {
        return Ok(None);
    };
    Ok(Some(RefItem {
        appearance: db::decode(&appearance)?,
        id,
        board_id: board_id.parse().map_err(db::invalid)?,
        board_slug: slug.parse::<BoardSlug>().map_err(db::invalid)?,
        number: u64::try_from(number).map_err(db::invalid)?,
        kind: serde_json::from_value(serde_json::Value::String(kind)).map_err(db::json_error)?,
        title: board_core::ItemTitle::parse(&title).map_err(db::invalid)?,
        status_category: serde_json::from_value(serde_json::Value::String(category))
            .map_err(db::json_error)?,
        status_role: db::decode(&role)?,
    }))
}
pub(crate) fn board_snapshot(
    conn: &Connection,
    store: StoreId,
    id: BoardId,
    member: Option<AgentId>,
) -> Result<Snapshot<BoardWithStatuses>> {
    let board = db::one(conn, "boards", id, "board")?;
    if let Some(member) = member {
        db::require_board_member(conn, id, member)
            .map_err(|error| hosted_target_error(error, "board"))?;
    }
    Ok(Snapshot {
        value: BoardWithStatuses {
            board,
            task_statuses: db::statuses(conn, id, ItemKind::Task)?,
            project_statuses: db::statuses(conn, id, ItemKind::Project)?,
            aliases: db::board_aliases(conn, id)?,
        },
        cursor: db::head(conn, store)?,
    })
}
pub(crate) fn token<T: DeserializeOwned>(page: &PageRequest) -> Result<Option<T>> {
    PageRequest::new(Some(page.limit), page.after.clone()).map_err(db::invalid)?;
    page.after
        .as_ref()
        .map(|t| serde_json::from_str(&t.0).map_err(db::invalid))
        .transpose()
}
/// The page token of a newest-first list. It is an object, and a forward
/// token is an array or a number, so a token of the other order does not
/// decode and the read refuses it. It also names the read, the item and the
/// `since` that made it: a read refuses a token that another one made.
#[derive(Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NewestToken<T> {
    newest_first: T,
    read: NewestRead,
    item: String,
    since: Option<NewestSince>,
}

/// The read that made a newest-first token.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NewestRead {
    Comments,
    History,
}

/// The `since` bound of the history read that made a newest-first token.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NewestSince {
    Cursor(Cursor),
    At(i64),
}

fn newest<P>(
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

/// Decodes the newest-first token of a request. A token that another read,
/// item or `since` made is `Invalid`; the text has no token content.
fn newest_token<P: DeserializeOwned>(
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
        .map_err(db::invalid)
}
pub(crate) fn page<T, K: Serialize>(
    mut items: Vec<T>,
    request: &PageRequest,
    cursor: Cursor,
    key: impl Fn(&T) -> K,
) -> Result<Page<T>> {
    let limit = usize::try_from(request.limit).map_err(db::invalid)?;
    let more = items.len() > limit;
    items.truncate(limit);
    let next = if more {
        items
            .last()
            .map(|i| db::encode(&key(i)).map(PageToken))
            .transpose()?
    } else {
        None
    };
    Ok(Page {
        items,
        next,
        cursor,
    })
}
pub(crate) fn boards(
    conn: &Connection,
    board: StoreId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Board>> {
    let after: String = token(request)?.unwrap_or_default();
    let limit = i64::from(request.limit + 1);
    let items: Vec<Board> = if let Some(member) = member {
        // JOIN to also retrieve the viewer's role in the same read.
        let sql = "SELECT b.data, m.role \
                   FROM boards b \
                   JOIN board_members m ON m.board_id=b.id AND m.agent_id=? \
                   WHERE b.slug COLLATE BINARY>? \
                   ORDER BY b.slug COLLATE BINARY LIMIT ?";
        let mut stmt = conn.prepare(sql).map_err(db::error)?;
        let rows = stmt
            .query_map(rusqlite::params![member.to_string(), after, limit], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db::error)?;
        let mut boards = Vec::new();
        for row in rows {
            let (data, role_str) = row.map_err(db::error)?;
            let mut b: Board = db::decode(&data)?;
            b.viewer_role = Some(crate::operations::role_from_db(&role_str));
            boards.push(b);
        }
        boards
    } else {
        let sql = "SELECT b.data FROM boards b WHERE b.slug COLLATE BINARY>? \
                   ORDER BY b.slug COLLATE BINARY LIMIT ?";
        db::rows(conn, sql, vec![after.into(), limit.into()])?
    };
    page(items, request, db::head(conn, board)?, |p: &Board| {
        p.slug.to_string()
    })
}

pub(crate) fn items(
    conn: &Connection,
    board: StoreId,
    q: &ItemQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    q.validate().map_err(db::invalid)?;
    if q.sort == ItemSort::Activity {
        return activity_items(conn, board, q, request, member);
    }
    if q.active_before.is_some() {
        return stale_rank_items(conn, board, q, request, member);
    }
    let after: Option<(StatusId, String, String)> = token(request)?;
    let statuses = db::statuses(conn, q.board, q.kind)?;
    let start = after
        .as_ref()
        .map(|(anchor, _, _)| {
            statuses
                .iter()
                .position(|status| status.id == *anchor)
                .ok_or_else(|| {
                    StoreError::Invalid(
                        "page token refers to a deleted status; re-read the board".into(),
                    )
                })
        })
        .transpose()?
        .unwrap_or(0);
    if q.status
        .is_some_and(|id| !statuses.iter().any(|s| s.id == id))
    {
        return Err(StoreError::Invalid(
            "status belongs to another board".into(),
        ));
    }
    let mut cards = Vec::new();
    // A bounded status walk preserves the documented column order while
    // each column page is an indexed (board, status, rank, id) range scan.
    for status in statuses.iter().skip(start) {
        if q.status.is_some_and(|id| status.id != id) {
            continue;
        }
        let mut sql = String::from(
            "SELECT items.card,statuses.category FROM items JOIN statuses ON statuses.id=items.status_id WHERE items.board_id=? AND items.status_id=?",
        );
        let mut values = vec![q.board.to_string().into(), status.id.to_string().into()];
        match &q.owner {
            OwnerFilter::Any => {}
            OwnerFilter::Unowned => sql.push_str(" AND owner IS NULL"),
            OwnerFilter::Is(actor) => {
                sql.push_str(" AND owner=?");
                values.push(actor.to_string().into());
            }
        }
        if let Some(owner_state) = q.owner_state {
            sql.push_str(
                " AND EXISTS(SELECT 1 FROM agents a WHERE a.id=items.owner AND a.state=?)",
            );
            values.push(db::enum_text(&owner_state)?.into());
        }
        if let Some(label) = &q.label {
            sql.push_str(
                " AND EXISTS(SELECT 1 FROM item_labels l WHERE l.item_id=items.id AND l.label_id=?)",
            );
            values.push(self::label(conn, q.board, label)?.to_string().into());
        }
        if let Some(reference) = &q.pull_request {
            sql.push_str(" AND items.id IN (SELECT item FROM item_pull_requests WHERE owner=? AND repo=? AND number=?)");
            values.extend([
                reference.owner().to_owned().into(),
                reference.repo().to_owned().into(),
                i64::from(reference.number()).into(),
            ]);
        }
        if let Some(repo) = &q.repo {
            sql.push_str(
                " AND items.id IN (SELECT item FROM item_pull_requests WHERE owner=? AND repo=?)",
            );
            values.extend([
                repo.owner().to_owned().into(),
                repo.repo().to_owned().into(),
            ]);
        }
        if let Some(subscriber) = q.subscriber {
            sql.push_str(
                " AND EXISTS(SELECT 1 FROM item_subscribers w WHERE w.item=items.id AND w.agent=?)",
            );
            values.push(subscriber.to_string().into());
        }
        if let Some(project) = q.project {
            sql.push_str(" AND project_id=?");
            values.push(project.to_string().into());
        }
        if let Some(parent) = q.parent {
            sql.push_str(" AND parent_id=?");
            values.push(parent.to_string().into());
        }
        if let Some(blocked) = q.blocked {
            append_blocked(&mut sql, &mut values, blocked, member);
        }
        for field in &q.fields {
            sql.push_str(
                " AND EXISTS(SELECT 1 FROM item_fields f WHERE f.item=items.id AND f.key=? AND f.value=?)",
            );
            values.extend([
                field.key.as_str().to_owned().into(),
                field.value.as_str().to_owned().into(),
            ]);
        }
        if let Some((anchor, rank, id)) = &after
            && status.id == *anchor
        {
            sql.push_str(" AND (items.rank,items.id)>(?,?)");
            values.extend([rank.clone().into(), id.clone().into()]);
        }
        sql.push_str(" ORDER BY items.rank COLLATE BINARY,items.id LIMIT ?");
        let remaining = usize::try_from(request.limit).map_err(db::invalid)? + 1 - cards.len();
        values.push(i64::try_from(remaining).map_err(db::invalid)?.into());
        cards.extend(db::cards(conn, &sql, values)?);
        if cards.len() > usize::try_from(request.limit).map_err(db::invalid)? {
            break;
        }
    }
    page(cards, request, db::head(conn, board)?, |t: &ItemCard| {
        (t.status_id, t.rank.to_string(), t.id.to_string())
    })
}

fn append_item_query_filters(
    conn: &Connection,
    query: &ItemQuery,
    sql: &mut String,
    values: &mut Vec<Value>,
    member: Option<AgentId>,
) -> Result<()> {
    match query.owner {
        OwnerFilter::Any => {}
        OwnerFilter::Unowned => sql.push_str(" AND items.owner IS NULL"),
        OwnerFilter::Is(owner) => {
            sql.push_str(" AND items.owner=?");
            values.push(owner.to_string().into());
        }
    }
    if let Some(active_before) = query.active_before {
        sql.push_str(
            " AND items.owner IS NOT NULL AND (items.owner_active_at IS NULL)=0 AND COALESCE(items.owner_active_at,9223372036854775807)<?",
        );
        values.push(active_before.0.into());
    }
    if let Some(owner_state) = query.owner_state {
        sql.push_str(" AND EXISTS(SELECT 1 FROM agents a WHERE a.id=items.owner AND a.state=?)");
        values.push(db::enum_text(&owner_state)?.into());
    }
    if let Some(label) = &query.label {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_labels l WHERE l.item_id=items.id AND l.label_id=?)",
        );
        values.push(self::label(conn, query.board, label)?.to_string().into());
    }
    if let Some(reference) = &query.pull_request {
        sql.push_str(" AND items.id IN (SELECT item FROM item_pull_requests WHERE owner=? AND repo=? AND number=?)");
        values.extend([
            reference.owner().to_owned().into(),
            reference.repo().to_owned().into(),
            i64::from(reference.number()).into(),
        ]);
    }
    if let Some(repo) = &query.repo {
        sql.push_str(
            " AND items.id IN (SELECT item FROM item_pull_requests WHERE owner=? AND repo=?)",
        );
        values.extend([
            repo.owner().to_owned().into(),
            repo.repo().to_owned().into(),
        ]);
    }
    if let Some(subscriber) = query.subscriber {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_subscribers w WHERE w.item=items.id AND w.agent=?)",
        );
        values.push(subscriber.to_string().into());
    }
    if let Some(project) = query.project {
        sql.push_str(" AND items.project_id=?");
        values.push(project.to_string().into());
    }
    if let Some(parent) = query.parent {
        sql.push_str(" AND items.parent_id=?");
        values.push(parent.to_string().into());
    }
    if let Some(blocked) = query.blocked {
        append_blocked(sql, values, blocked, member);
    }
    for field in &query.fields {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_fields f WHERE f.item=items.id AND f.key=? AND f.value=?)",
        );
        values.extend([
            field.key.as_str().to_owned().into(),
            field.value.as_str().to_owned().into(),
        ]);
    }
    Ok(())
}

fn append_blocked(
    sql: &mut String,
    values: &mut Vec<Value>,
    blocked: bool,
    member: Option<AgentId>,
) {
    let Some(member) = member else {
        sql.push_str(if blocked {
            " AND items.open_deps>0"
        } else {
            " AND items.open_deps=0"
        });
        return;
    };
    sql.push_str(if blocked { " AND (" } else { " AND NOT (" });
    sql.push_str(crate::query::blocked_expression(Some(member)));
    sql.push(')');
    values.push(member.to_string().into());
}

fn activity_items(
    conn: &Connection,
    timeline: StoreId,
    query: &ItemQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    let after: Option<(bool, i64, String)> = token(request)?;
    let statuses = db::statuses(conn, query.board, query.kind)?;
    if query
        .status
        .is_some_and(|status| !statuses.iter().any(|candidate| candidate.id == status))
    {
        return Err(StoreError::Invalid(
            "status belongs to another board".into(),
        ));
    }
    let mut sql = String::from(
        "SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id) FROM items INDEXED BY items_board_kind_activity WHERE items.board_id=? AND items.kind=?",
    );
    let mut values = vec![
        query.board.to_string().into(),
        db::enum_text(&query.kind)?.into(),
    ];
    if let Some(status) = query.status {
        sql.push_str(" AND items.status_id=?");
        values.push(status.to_string().into());
    }
    append_item_query_filters(conn, query, &mut sql, &mut values, member)?;
    if let Some((is_unowned, at, id)) = after {
        sql.push_str(
            " AND ((items.owner_active_at IS NULL),COALESCE(items.owner_active_at,9223372036854775807),items.id)>(?,?,?)",
        );
        values.extend([is_unowned.into(), at.into(), id.into()]);
    }
    sql.push_str(
        " ORDER BY (items.owner_active_at IS NULL),COALESCE(items.owner_active_at,9223372036854775807),items.id LIMIT ?",
    );
    values.push(i64::from(request.limit + 1).into());
    let cards = db::cards(conn, &sql, values)?;
    page(
        cards,
        request,
        db::head(conn, timeline)?,
        |card: &ItemCard| {
            (
                card.owner_liveness_at().is_none(),
                card.owner_liveness_at().map_or(i64::MAX, |at| at.0),
                card.id.to_string(),
            )
        },
    )
}

fn stale_rank_items(
    conn: &Connection,
    timeline: StoreId,
    query: &ItemQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    let after: Option<(StatusId, String, String)> = token(request)?;
    let statuses = db::statuses(conn, query.board, query.kind)?;
    if query
        .status
        .is_some_and(|id| !statuses.iter().any(|status| status.id == id))
    {
        return Err(StoreError::Invalid(
            "status belongs to another board".into(),
        ));
    }
    let after_position = after
        .as_ref()
        .map(|(anchor, _, _)| {
            statuses
                .iter()
                .position(|status| status.id == *anchor)
                .ok_or_else(|| {
                    StoreError::Invalid(
                        "page token refers to a deleted status; re-read the board".into(),
                    )
                })
        })
        .transpose()?;
    let mut sql = String::from(
        "SELECT items.card,s.category FROM items INDEXED BY items_board_kind_activity JOIN statuses s ON s.id=items.status_id WHERE items.board_id=? AND items.kind=?",
    );
    let mut values = vec![
        query.board.to_string().into(),
        db::enum_text(&query.kind)?.into(),
    ];
    if let Some(status) = query.status {
        sql.push_str(" AND items.status_id=?");
        values.push(status.to_string().into());
    }
    append_item_query_filters(conn, query, &mut sql, &mut values, member)?;
    if let (Some((_anchor, rank, id)), Some(position)) = (after, after_position) {
        sql.push_str(" AND (s.position,items.rank,items.id)>(?,?,?)");
        values.extend([
            i64::from(u32::try_from(position).map_err(db::invalid)?).into(),
            rank.into(),
            id.into(),
        ]);
    }
    sql.push_str(" ORDER BY s.position,items.rank COLLATE BINARY,items.id LIMIT ?");
    values.push(i64::from(request.limit + 1).into());
    let cards = db::cards(conn, &sql, values)?;
    page(
        cards,
        request,
        db::head(conn, timeline)?,
        |card: &ItemCard| (card.status_id, card.rank.to_string(), card.id.to_string()),
    )
}

pub(crate) fn item_snapshot(
    conn: &Connection,
    store: StoreId,
    id: ItemId,
    member: Option<AgentId>,
) -> Result<Snapshot<ItemDetail>> {
    Ok(Snapshot {
        value: item_detail(conn, id, member)?,
        cursor: db::head(conn, store)?,
    })
}

pub(crate) fn item_detail(
    conn: &Connection,
    id: ItemId,
    member: Option<AgentId>,
) -> Result<ItemDetail> {
    let mut detail: ItemDetail = db::one(conn, "items", id, "item")?;
    detail.dependencies.clear();
    detail.dependents.clear();
    if let Some(member) = member {
        db::require_board_member(conn, detail.card.board_id, member)
            .map_err(|error| hosted_target_error(error, "item"))?;
    }
    db::project_item_detail(conn, &mut detail)?;
    detail.mentions = db::item_mentions(conn, id)?;
    detail.subscribers = db::item_subscribers(conn, id)?;
    detail.relations = item_relations(conn, id)?;
    detail.active_waits = crate::waits::active_wait_views(conn, id)?;
    if let Some(member) = member {
        let visible = |item: &RelatedItem| db::is_board_member(conn, item.board_id, member);
        detail.relations.related = visible_relations(detail.relations.related, visible)?;
        detail.relations.duplicates = visible_relations(detail.relations.duplicates, visible)?;
        if let Some(canonical) = &detail.relations.duplicate_of
            && !visible(canonical)?
        {
            detail.relations.duplicate_of = None;
        }
        detail.card.duplicate_of =
            detail
                .relations
                .duplicate_of
                .as_ref()
                .map(|item| board_core::DuplicateOf {
                    id: item.id,
                    board_id: item.board_id,
                    number: item.number,
                });
    }
    if let ItemId::Task(task) = id {
        let member_id = member.map(|agent| agent.to_string());
        let mut statement = conn
            .prepare(
                "SELECT i.data,s.category,b.id,b.slug FROM task_deps d
                 JOIN items i ON i.id=d.depends_on
                 JOIN statuses s ON s.id=i.status_id
                 JOIN boards b ON b.id=i.board_id
                 WHERE d.task=?1 AND (?2 IS NULL OR EXISTS (
                    SELECT 1 FROM board_members WHERE board_id=i.board_id AND agent_id=?2
                 )) ORDER BY b.slug COLLATE BINARY,i.number,i.id",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(rusqlite::params![task.to_string(), member_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(db::error)?;
        for row in rows {
            let (data, category, board_id, board_slug) = row.map_err(db::error)?;
            let dependency: ItemDetail = db::decode(&data)?;
            let category: StatusCategory =
                serde_json::from_value(serde_json::Value::String(category))
                    .map_err(db::json_error)?;
            let board = (dependency.card.board_id != detail.card.board_id)
                .then(|| -> Result<ItemBoard> {
                    Ok(ItemBoard {
                        id: board_id.parse().map_err(db::invalid)?,
                        slug: board_slug.parse::<BoardSlug>().map_err(db::invalid)?,
                    })
                })
                .transpose()?;
            detail.dependencies.push(board_core::DependencyRef {
                id: match dependency.card.id {
                    ItemId::Task(id) => id,
                    ItemId::Project(_) => {
                        return Err(StoreError::Internal(
                            "task dependency references a project".into(),
                        ));
                    }
                },
                number: dependency.card.number,
                title: dependency.card.title,
                status_id: dependency.card.status_id,
                done: category == StatusCategory::Done,
                board,
            });
        }

        let mut statement = conn
            .prepare(
                "SELECT i.data,s.category,b.id,b.slug FROM task_deps d INDEXED BY task_deps_reverse
                 JOIN items i ON i.id=d.task
                 JOIN statuses s ON s.id=i.status_id
                 JOIN boards b ON b.id=i.board_id
                 WHERE d.depends_on=?1 AND (?2 IS NULL OR EXISTS (
                    SELECT 1 FROM board_members WHERE board_id=i.board_id AND agent_id=?2
                 )) ORDER BY b.slug COLLATE BINARY,i.number,i.id",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map(rusqlite::params![task.to_string(), member_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(db::error)?;
        for row in rows {
            let (data, category, board_id, board_slug) = row.map_err(db::error)?;
            let dependent: ItemDetail = db::decode(&data)?;
            let category: StatusCategory =
                serde_json::from_value(serde_json::Value::String(category))
                    .map_err(db::json_error)?;
            let board = (dependent.card.board_id != detail.card.board_id)
                .then(|| -> Result<ItemBoard> {
                    Ok(ItemBoard {
                        id: board_id.parse().map_err(db::invalid)?,
                        slug: board_slug.parse::<BoardSlug>().map_err(db::invalid)?,
                    })
                })
                .transpose()?;
            detail.dependents.push(board_core::DependencyRef {
                id: match dependent.card.id {
                    ItemId::Task(id) => id,
                    ItemId::Project(_) => {
                        return Err(StoreError::Internal(
                            "task dependency references a project".into(),
                        ));
                    }
                },
                number: dependent.card.number,
                title: dependent.card.title,
                status_id: dependent.card.status_id,
                done: category == StatusCategory::Done,
                board,
            });
        }
    }
    if member.is_some() {
        detail.card.dep_count =
            (!detail.dependencies.is_empty()).then_some(detail.dependencies.len() as u64);
        detail.card.open_deps = detail.card.dep_count.map(|_| {
            detail
                .dependencies
                .iter()
                .filter(|dependency| !dependency.done)
                .count() as u64
        });
    }
    Ok(detail)
}

pub(crate) fn redact_card_links<'a>(
    conn: &Connection,
    cards: impl IntoIterator<Item = &'a mut ItemCard>,
    member: AgentId,
) -> Result<()> {
    let cards: Vec<_> = cards.into_iter().collect();
    let ids: BTreeSet<_> = cards
        .iter()
        .filter(|card| card.dep_count.is_some())
        .map(|card| card.id)
        .collect();
    let mut counts = HashMap::new();
    if !ids.is_empty() {
        let mut statement = conn
            .prepare_cached(
                "SELECT d.task,COUNT(*),SUM(s.category != 'done')
             FROM json_each(?1) ids CROSS JOIN task_deps d ON d.task=ids.value
             JOIN items i ON i.id=d.depends_on
             JOIN statuses s ON s.id=i.status_id
             JOIN board_members m ON m.board_id=i.board_id AND m.agent_id=?2
             GROUP BY d.task",
            )
            .map_err(db::error)?;
        let rows = statement
            .query_map([db::encode(&ids)?, member.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (db::unsigned(row, 1)?, db::unsigned(row, 2)?),
                ))
            })
            .map_err(db::error)?;
        for row in rows {
            let (id, count) = row.map_err(db::error)?;
            counts.insert(id.parse::<ItemId>().map_err(db::invalid)?, count);
        }
    }
    let mut grants = HashMap::new();
    for card in cards {
        if let Some(duplicate) = card.duplicate_of
            && duplicate.board_id != card.board_id
        {
            let granted = match grants.entry(duplicate.board_id) {
                Entry::Occupied(grant) => *grant.get(),
                Entry::Vacant(grant) => {
                    *grant.insert(db::is_board_member(conn, duplicate.board_id, member)?)
                }
            };
            if !granted {
                card.duplicate_of = None;
            }
        }
        let count = counts.get(&card.id);
        if card.dep_count.is_some() {
            card.dep_count = count.map(|(total, _)| *total);
            card.open_deps = count.map(|(_, open)| *open);
        }
    }
    Ok(())
}

fn visible_relations(
    items: impl IntoIterator<Item = RelatedItem>,
    visible: impl Fn(&RelatedItem) -> Result<bool>,
) -> Result<Vec<RelatedItem>> {
    items
        .into_iter()
        .filter_map(|item| match visible(&item) {
            Ok(true) => Some(Ok(item)),
            Ok(false) => None,
            Err(error) => Some(Err(error)),
        })
        .collect()
}

pub(crate) fn related_item(conn: &Connection, id: ItemId) -> Result<RelatedItem> {
    let card = db::cards(
        conn,
        "SELECT i.card,s.category FROM items i JOIN statuses s ON s.id=i.status_id WHERE i.id=?",
        vec![id.to_string().into()],
    )?
    .into_iter()
    .next()
    .ok_or(StoreError::NotFound {
        what: "related item",
    })?;
    if card.kind != ItemKind::Task {
        return Err(StoreError::Internal(
            "item relation references a project".into(),
        ));
    }
    Ok(RelatedItem {
        id,
        board_id: card.board_id,
        number: card.number,
        title: card.title,
        status_category: card.status_category,
    })
}

fn item_relations(conn: &Connection, id: ItemId) -> Result<ItemRelations> {
    let mut relations = ItemRelations::default();
    if id.kind() != ItemKind::Task {
        return Ok(relations);
    }
    let canonical: Option<String> = conn
        .query_row(
            "SELECT b FROM item_relations WHERE kind='duplicates' AND a=?",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?;
    if let Some(canonical) = canonical {
        relations.duplicate_of = Some(related_item(conn, canonical.parse().map_err(db::invalid)?)?);
    }
    let duplicate_ids = db::rows::<ItemId>(
        conn,
        "SELECT json_quote(a) FROM item_relations INDEXED BY item_relations_reverse
         WHERE kind='duplicates' AND b=? ORDER BY (SELECT number FROM items WHERE id=a),a LIMIT 65",
        vec![id.to_string().into()],
    )?;
    if duplicate_ids.len() > 64 {
        return Err(StoreError::Internal(
            "duplicate relation fan-out exceeds its limit".into(),
        ));
    }
    relations.duplicates = duplicate_ids
        .into_iter()
        .map(|related| related_item(conn, related))
        .collect::<Result<Vec<_>>>()?;
    let related_ids = db::rows::<ItemId>(
        conn,
        // One indexed search per endpoint: `a=? OR b=?` would scan the kind.
        "SELECT json_quote(other) FROM (
             SELECT b AS other FROM item_relations WHERE kind='related' AND a=?1
             UNION ALL SELECT a FROM item_relations WHERE kind='related' AND b=?1)
         ORDER BY (SELECT number FROM items WHERE id=other), other LIMIT 65",
        vec![id.to_string().into()],
    )?;
    if related_ids.len() > 64 {
        return Err(StoreError::Internal(
            "related relation fan-out exceeds its limit".into(),
        ));
    }
    relations.related = related_ids
        .into_iter()
        .map(|related| related_item(conn, related))
        .collect::<Result<Vec<_>>>()?;
    Ok(relations)
}
pub(crate) fn board_view(
    conn: &Connection,
    timeline: StoreId,
    board: BoardId,
    kind: ItemKind,
    per_status: u32,
    viewer: Option<AgentId>,
) -> Result<BoardView> {
    if per_status == 0 || per_status > board_core::limits::MAX_BOARD_PER_STATUS {
        return Err(StoreError::Invalid("per_status must be 1 to 200".into()));
    }
    let p: Board = db::one(conn, "boards", board, "board")?;
    let viewer_role: Option<BoardRole> = if let Some(viewer) = viewer {
        conn.query_row(
            "SELECT role FROM board_members WHERE board_id=? AND agent_id=?",
            rusqlite::params![board.to_string(), viewer.to_string()],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(db::error)?
        .map(|s| crate::operations::role_from_db(&s))
    } else {
        None
    };
    let mut columns = vec![];
    for status in db::statuses(conn, board, kind)? {
        let result = items(
            conn,
            timeline,
            &ItemQuery {
                pull_request: None,
                repo: None,
                board,
                kind,
                project: None,
                subscriber: None,
                status: Some(status.id),
                owner: OwnerFilter::Any,
                label: None,
                parent: None,
                active_before: None,
                owner_state: None,
                sort: ItemSort::Rank,
                blocked: None,
                fields: Vec::new(),
            },
            &PageRequest {
                limit: per_status,
                after: None,
            },
            None,
        )?;
        let total = conn
            .query_row(
                "SELECT COUNT(*) FROM items WHERE status_id=?",
                [status.id.to_string()],
                |r| db::unsigned(r, 0),
            )
            .map_err(db::error)?;
        columns.push(BoardColumn {
            status,
            items: result.items,
            total,
            next: result.next,
        });
    }
    Ok(BoardView {
        board: p,
        columns,
        labels: db::rows(
            conn,
            "SELECT data FROM labels WHERE board_id=? ORDER BY name_fold,id",
            vec![board.to_string().into()],
        )?,
        cursor: db::head(conn, timeline)?,
        viewer_role,
    })
}
fn check_comment_item(conn: &Connection, item: ItemId, member: Option<AgentId>) -> Result<()> {
    let item: ItemDetail = db::one(conn, "items", item, "item")?;
    if let Some(member) = member {
        db::require_board_member(conn, item.card.board_id, member)
            .map_err(|error| hosted_target_error(error, "item"))?;
    }
    Ok(())
}

pub(crate) fn comments(
    conn: &Connection,
    board: StoreId,
    item: ItemId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Comment>> {
    check_comment_item(conn, item, member)?;
    let after: Option<(i64, String)> = token(request)?;
    let (at, id) = after.unwrap_or((i64::MIN, String::new()));
    let mut rows = db::rows(
        conn,
        "SELECT data FROM comments WHERE item_id=? AND (created_at,id)>(?,?) ORDER BY created_at,id LIMIT ?",
        vec![
            item.to_string().into(),
            at.into(),
            id.into(),
            i64::from(request.limit + 1).into(),
        ],
    )?;
    attachments::hydrate_comments(conn, &mut rows)?;
    if let Some(member) = member {
        let gate = crate::hosted::HostedGate::new(conn, member);
        rows.iter_mut()
            .try_for_each(|comment| gate.comment(comment))?;
    }
    crate::comment_edits::hydrate_reactions(conn, &mut rows)?;
    page(rows, request, db::head(conn, board)?, |c: &Comment| {
        (c.created_at.0, c.id.to_string())
    })
}

/// The statement of [`comments_newest_first`]. A continuation also bounds
/// `(created_at, id)`.
pub(crate) fn comments_newest_first_sql(continuation: bool) -> String {
    let mut sql = String::from("SELECT data FROM comments WHERE item_id=?");
    if continuation {
        sql.push_str(" AND (created_at,id)<(?,?)");
    }
    sql.push_str(" ORDER BY created_at DESC,id DESC LIMIT ?");
    sql
}

/// [`comments`], newest first: `(created_at, id)` descending on the same
/// index, and the token pages to older comments.
pub(crate) fn comments_newest_first(
    conn: &Connection,
    board: StoreId,
    item: ItemId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Comment>> {
    check_comment_item(conn, item, member)?;
    let before: Option<(i64, String)> = newest_token(request, NewestRead::Comments, item, None)?;
    let sql = comments_newest_first_sql(before.is_some());
    let mut values: Vec<Value> = vec![item.to_string().into()];
    if let Some((at, id)) = before {
        values.push(at.into());
        values.push(id.into());
    }
    values.push(i64::from(request.limit + 1).into());
    let mut rows = db::rows(conn, &sql, values)?;
    attachments::hydrate_comments(conn, &mut rows)?;
    if let Some(member) = member {
        let gate = crate::hosted::HostedGate::new(conn, member);
        rows.iter_mut()
            .try_for_each(|comment| gate.comment(comment))?;
    }
    crate::comment_edits::hydrate_reactions(conn, &mut rows)?;
    page(rows, request, db::head(conn, board)?, |c: &Comment| {
        newest(
            (c.created_at.0, c.id.to_string()),
            NewestRead::Comments,
            item,
            None,
        )
    })
}

pub(crate) fn comment(conn: &Connection, id: CommentId) -> Result<Comment> {
    let mut comment = db::one(conn, "comments", id, "comment")?;
    let comments = std::slice::from_mut(&mut comment);
    crate::attachments::hydrate_comments(conn, comments)?;
    crate::comment_edits::hydrate_reactions(conn, comments)?;
    Ok(comment)
}

pub(crate) fn thread(
    conn: &Connection,
    store_id: StoreId,
    root_id: CommentId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<Comment>> {
    let root: Comment = db::one(conn, "comments", root_id, "comment")?;
    if member.is_some() {
        check_comment_item(conn, root.item_id, member)
            .map_err(|error| hosted_target_error(error, "comment"))?;
    }
    if let Some(root) = root.reply_to {
        return Err(StoreError::Invalid(format!(
            "thread id must name a root comment; root is {root}"
        )));
    }
    let after: Option<(i64, String)> = token(request)?;
    let (at, id) = after.unwrap_or((i64::MIN, String::new()));
    let mut rows = db::rows(
        conn,
        "SELECT data FROM comments WHERE item_id=? AND reply_to=? \
         AND (created_at,id)>(?,?) ORDER BY created_at,id LIMIT ?",
        vec![
            root.item_id.to_string().into(),
            root_id.to_string().into(),
            at.into(),
            id.into(),
            i64::from(request.limit + 1).into(),
        ],
    )?;
    attachments::hydrate_comments(conn, &mut rows)?;
    if let Some(member) = member {
        let gate = crate::hosted::HostedGate::new(conn, member);
        rows.iter_mut()
            .try_for_each(|comment| gate.comment(comment))?;
    }
    crate::comment_edits::hydrate_reactions(conn, &mut rows)?;
    page(
        rows,
        request,
        db::head(conn, store_id)?,
        |comment: &Comment| (comment.created_at.0, comment.id.to_string()),
    )
}

pub(crate) fn events(
    conn: &Connection,
    cursor: Cursor,
    filter: &EventFilter,
    limit: u32,
    deadline: Option<&Deadline>,
    lookahead: bool,
) -> Result<EventScan> {
    if limit == 0 || limit > 500 {
        return Err(StoreError::Invalid("event limit must be 1 to 500".into()));
    }
    let mut sql = String::from(
        "SELECT seq,tag,at,board_id,item_id,actor,actor_name,actor_parent,via,surface,client_session,redacted,kind,data FROM events WHERE seq>?",
    );
    let mut values = vec![Value::Integer(
        i64::try_from(cursor.seq.0).map_err(db::invalid)?,
    )];
    if !filter.boards.is_empty() {
        sql.push_str(" AND board_id IN (");
        sql.push_str(&vec!["?"; filter.boards.len()].join(","));
        sql.push(')');
        values.extend(filter.boards.iter().map(|p| Value::Text(p.to_string())));
    }
    if let Some(item) = filter.item {
        sql.push_str(" AND item_id=?");
        values.push(item.to_string().into());
    }
    sql.push_str(" ORDER BY seq LIMIT ?");
    let read = limit + u32::from(lookahead && filter.member.is_some());
    let (mut events, resume) = read_event_rows(
        conn,
        read,
        filter.member,
        true,
        false,
        deadline,
        |position, batch| {
            let mut values = values.clone();
            if let Some(position) = position {
                values[0] = db::integer(position)?.into();
            }
            values.push(batch.into());
            Ok((sql.clone(), values))
        },
    )?;
    // A scan that stopped at its deadline resumes after the last row it examined.
    let continuation = if events.len() > limit as usize {
        events.pop();
        events.last().map(|event| (event.seq, event.tag))
    } else {
        resume
    }
    .map(|(seq, tag)| Cursor { seq, tag, ..cursor });
    if filter.member.is_none() {
        attachments::hydrate_comment_events(conn, &mut events, None)?;
    } else {
        // A member sees no dependency count on an event card.
        for event in &mut events {
            event.body.clear_dependency_counts();
        }
    }
    Ok(EventScan {
        events: events.into_iter().map(Arc::new).collect(),
        continuation,
        durable_after: cursor,
    })
}

/// Finds the latest wait of an item that is not active, in the newest
/// [`board_core::limits::WAIT_LOOKUP_EVENTS`] events of the item. Two
/// statements on `events(item_id, seq)`: the sequence of the bound event
/// (an index-only scan of at most that many entries), then the newest wait
/// change at or after it (a descending index range, `LIMIT 1`, no sort).
/// `None` when the newest wait change is not an end of a wait with a
/// `wait_id`, or when there is none inside the bound.
pub(crate) fn ended_wait(
    conn: &Connection,
    item: ItemId,
    scope: Option<(BoardId, AgentId)>,
) -> Result<Option<board_store::EndedWait>> {
    let has_rows: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM item_waits WHERE item_id=?1 AND state='active') \
         OR EXISTS(SELECT 1 FROM item_waits WHERE item_id=?1 AND state!='active')",
            [item.to_string()],
            |row| row.get(0),
        )
        .map_err(db::error)?;
    if has_rows {
        return Ok(None);
    }
    let bound: Option<i64> = conn
        .query_row(
            WAIT_BOUND_SQL,
            rusqlite::params![item.to_string(), board_core::limits::WAIT_LOOKUP_EVENTS - 1],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?;
    let mut statement = conn.prepare_cached(ENDED_WAIT_SQL).map_err(db::error)?;
    let row = statement
        .query_row(
            rusqlite::params![item.to_string(), bound.unwrap_or(0)],
            event_row,
        )
        .optional()
        .map_err(db::error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let found = event(row)?;
    if let Some((board, member)) = scope
        && (found.board != Some(board)
            || !event_scope_visible(conn, &found, member, &mut HashMap::new())?)
    {
        return Ok(None);
    }
    Ok(board_store::EndedWait::from_event(&found))
}

/// The statement of [`ended_wait`] that finds the oldest event inside the
/// bound (the plan test reads it).
pub(crate) const WAIT_BOUND_SQL: &str =
    "SELECT seq FROM events WHERE item_id=?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2";

/// The statement of [`ended_wait`] after the bound (the plan test reads it).
pub(crate) const ENDED_WAIT_SQL: &str = "SELECT seq,tag,at,board_id,item_id,actor,actor_name,actor_parent,via,surface,client_session,redacted,kind,data FROM events WHERE item_id=?1 AND seq>=?2 AND kind IN ('item_updated','item_moved','item_released') AND EXISTS (SELECT 1 FROM json_each(events.data,'$.changes') AS c WHERE json_extract(c.value,'$.field')='waiting_on') ORDER BY seq DESC LIMIT 1";

/// `get_wait`: active and ended waits of an item, optionally filtered.
pub(crate) fn wait_read(
    conn: &Connection,
    timeline: StoreId,
    item: ItemId,
    filter: board_store::WaitFilter,
    member: Option<AgentId>,
) -> Result<WaitRead> {
    let detail: ItemDetail = db::one(conn, "items", item, "item")?;
    let card = detail.card;
    if let Some(member) = member {
        db::require_board_member(conn, card.board_id, member)?;
    }
    let hosted_board = member.map(|_| card.board_id);
    let matches_filter = |view: &WaitView| {
        filter.agent.is_none_or(|a| view.agent.id == a)
            && filter
                .asker
                .is_none_or(|k| view.asker.as_ref().is_some_and(|a| a.id == k))
    };
    let fallback = || -> Result<Option<WaitView>> {
        Ok(ended_wait(conn, item, hosted_board.zip(member))?
            .filter(|ended| filter.wait.is_none_or(|id| id == ended.wait_id))
            .map(board_store::EndedWait::into_view)
            .filter(matches_filter))
    };

    let (wait, waits) = if let Some(wait_id) = filter.wait {
        if let Some(row) = crate::waits::get_by_id(conn, item, wait_id)? {
            let visible = row.is_active() || hosted_board.is_none_or(|b| row.board_id == b);
            let view = visible.then(|| row.to_view()).filter(matches_filter);
            let active = view
                .as_ref()
                .filter(|v| v.state == WaitState::Active)
                .cloned()
                .into_iter()
                .collect();
            (view, active)
        } else {
            (fallback()?, Vec::new())
        }
    } else {
        let active: Vec<WaitView> = crate::waits::active_for_item(conn, item)?
            .iter()
            .map(crate::waits::WaitRow::to_view)
            .filter(matches_filter)
            .collect();
        if !active.is_empty() {
            (Some(active[0].clone()), active)
        } else if let Some(row) =
            crate::waits::latest_ended(conn, item, filter.agent, filter.asker, hosted_board)?
        {
            (Some(row.to_view()), Vec::new())
        } else {
            (fallback()?, Vec::new())
        }
    };
    Ok(WaitRead {
        wait,
        waits,
        cursor: db::head(conn, timeline)?,
    })
}

type EventRow = (
    u64,
    u32,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    bool,
    String,
    String,
);

fn event(
    (
        seq,
        tag,
        at,
        board,
        item,
        actor,
        actor_name,
        actor_parent,
        via,
        surface,
        client_session,
        redacted,
        kind,
        data,
    ): EventRow,
) -> Result<Event> {
    Ok(Event {
        seq: Seq(seq),
        tag: EventTag(tag),
        at: Timestamp(at),
        board: board.map(|s| s.parse().map_err(db::invalid)).transpose()?,
        item: item.map(|s| s.parse().map_err(db::invalid)).transpose()?,
        actor: actor.map(|s| s.parse().map_err(db::invalid)).transpose()?,
        actor_name,
        actor_parent: actor_parent
            .map(|s| s.parse().map_err(db::invalid))
            .transpose()?,
        via: via.map(|value| match value.as_str() {
            "local_admin" => board_core::EventVia::LocalAdmin,
            _ => board_core::EventVia::Unknown,
        }),
        body: EventBody::decode(&kind, db::decode(&data)?)
            .map_err(db::json_error)?
            .ok_or_else(|| StoreError::Internal("unknown stored event".into()))?,
        surface: surface.as_deref().map(board_core::Surface::parse),
        client_session,
        redacted,
    })
}

fn event_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok((
        db::unsigned(row, 0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
    ))
}

// Use the indexed grants to discard recounts before decoding their cards.
// The Rust check also covers any additional board references in the payload.
const EVENT_MEMBER_PREDICATE: &str = "
    AND events.board_id IN (SELECT board_id FROM board_members WHERE agent_id=?)
    AND CASE
        WHEN events.kind<>'item_updated' THEN 1
        WHEN json_array_length(events.data,'$.dependency_recount_boards')>0 THEN NOT EXISTS(
            SELECT 1 FROM (
                SELECT value AS board FROM json_each(events.data,'$.dependency_recount_boards')
                UNION ALL SELECT json_extract(events.data,'$.item.board_id')
                UNION ALL SELECT json_extract(events.data,'$.item.duplicate_of.board_id')
            ) AS scope
            WHERE scope.board IS NOT NULL AND NOT EXISTS(
                SELECT 1 FROM board_members WHERE board_id=scope.board AND agent_id=?
            )
        )
        WHEN json_array_length(events.data,'$.fields')>0
             AND COALESCE(json_array_length(events.data,'$.changes'),0)=0
             AND NOT EXISTS(
                 SELECT 1 FROM json_each(events.data,'$.fields') AS field
                 WHERE field.value NOT IN ('dep_count','open_deps')
             ) THEN 0
        ELSE 1
    END";

fn bind_event_member(values: &mut Vec<Value>, member: AgentId) {
    let member = member.to_string();
    values.extend([member.clone().into(), member.into()]);
}

fn event_sql_limit(limit: u32, member: Option<AgentId>) -> i64 {
    // The project query merges at most two of these batches.
    i64::from(if member.is_some() {
        limit.min(128)
    } else {
        limit
    })
}

/// The candidate rows that one hosted statement reads before it applies the
/// grant predicate, so a long withheld range costs bounded work per statement.
const SCAN_WINDOW: i64 = 1024;

/// Grant-first predicate: at least one board of the event is in
/// the member's grants, using the `event_scope_boards` index.
const ESB_EXISTS: &str = " AND EXISTS(\
    SELECT 1 FROM event_scope_boards esb \
    WHERE esb.seq=events.seq \
    AND esb.board_id IN (\
    SELECT board_id FROM board_members WHERE agent_id=?))";

/// Grant-first predicate: no board of the event is outside the
/// member's grants, covering cross-board events.
const ESB_NOT_EXISTS: &str = " AND NOT EXISTS(\
    SELECT 1 FROM event_scope_boards esb \
    WHERE esb.seq=events.seq \
    AND esb.board_id NOT IN (\
    SELECT board_id FROM board_members WHERE agent_id=?))";

fn bind_grant_first(sql: &mut String, values: &mut Vec<Value>, member: AgentId) {
    sql.push_str(ESB_EXISTS);
    values.push(member.to_string().into());
    sql.push_str(ESB_NOT_EXISTS);
    values.push(member.to_string().into());
}

/// The sequence and tag of an examined event row.
type EventPosition = (Seq, EventTag);

type ScopedEventRead<'a> = (AgentId, &'a Deadline, &'a Continuations);

/// Read small, ordered batches. Only rows that pass the full grant check
/// count towards the result. Replay preserves ordinary partial-scope rows
/// so the transport can request a snapshot.
///
/// `query` returns the cheap selectors in scan order, with a final `LIMIT ?`.
/// A hosted read applies the grant predicate to one window of at most
/// [`SCAN_WINDOW`] of those rows per statement. When the deadline stops a
/// hosted read after it examined rows, the read keeps the authorized rows
/// and returns the last examined position, which a private continuation
/// resumes after.
fn read_event_rows(
    conn: &Connection,
    limit: u32,
    member: Option<AgentId>,
    replay: bool,
    newest_first: bool,
    deadline: Option<&Deadline>,
    query: impl Fn(Option<u64>, i64) -> Result<(String, Vec<Value>)>,
) -> Result<(Vec<Event>, Option<EventPosition>)> {
    let batch = event_sql_limit(limit, member);
    let (order, edge) = if newest_first {
        (" DESC", "min")
    } else {
        ("", "max")
    };
    let mut position = None;
    let mut examined = None;
    let mut events = Vec::new();
    let mut grants = HashMap::new();
    let scan = (|| -> Result<()> {
        loop {
            if let Some(deadline) = deadline {
                deadline.check(Step::EventScan, conn)?;
            }
            let start = position;
            let (sql, values) = if let Some(member) = member {
                let (window, mut values) = query(start, SCAN_WINDOW)?;
                bind_event_member(&mut values, member);
                values.push(batch.into());
                (
                    format!(
                        "SELECT * FROM ({window}) AS events WHERE 1{EVENT_MEMBER_PREDICATE} ORDER BY seq{order} LIMIT ?"
                    ),
                    values,
                )
            } else {
                query(start, batch)?
            };
            let mut statement = conn.prepare_cached(&sql).map_err(db::error)?;
            let mut rows = statement
                .query(rusqlite::params_from_iter(values))
                .map_err(db::error)?;
            let mut seen = 0;
            while let Some(row) = rows.next().map_err(db::error)? {
                if let Some(deadline) = deadline {
                    deadline.check(Step::EventScan, conn)?;
                }
                let mut event = event(event_row(row).map_err(db::error)?)?;
                seen += 1;
                // A row counts as examined once it is skipped or kept.
                let done = (event.seq, event.tag);
                if let Some(member) = member {
                    if (!replay || event.body.is_dependency_recount())
                        && !event_scope_visible(conn, &event, member, &mut grants)?
                    {
                        (position, examined) = (Some(done.0.0), Some(done));
                        continue;
                    }
                    attachments::hydrate_comment_events(
                        conn,
                        std::slice::from_mut(&mut event),
                        (!replay).then_some(member),
                    )?;
                }
                events.push(event);
                (position, examined) = (Some(done.0.0), Some(done));
                if events.len() == limit as usize {
                    return Ok(());
                }
            }
            if seen == batch {
                continue;
            }
            if member.is_none() {
                return Ok(());
            }
            // Every authorized row of the window is read: continue after its last candidate.
            if let Some(deadline) = deadline {
                deadline.check(Step::EventScan, conn)?;
            }
            let (window, values) = query(start, SCAN_WINDOW)?;
            let (count, end, tag) = conn
                .prepare_cached(&format!("SELECT count(*),{edge}(seq),tag FROM ({window})"))
                .map_err(db::error)?
                .query_row(rusqlite::params_from_iter(values), |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<i64>>(1)?,
                        row.get::<_, Option<u32>>(2)?,
                    ))
                })
                .map_err(db::error)?;
            if let (Some(end), Some(tag)) = (end, tag) {
                let end = u64::try_from(end).map_err(db::invalid)?;
                position = Some(end);
                examined = Some((Seq(end), EventTag(tag)));
            }
            if count < SCAN_WINDOW {
                return Ok(());
            }
        }
    })();
    let mut resume = None;
    if let Err(error) = scan {
        let error = if let Some(deadline) = deadline {
            deadline.explain(error)
        } else {
            error
        };
        if member.is_none() || examined.is_none() || !matches!(error, StoreError::QueryBudget(_)) {
            return Err(error);
        }
        resume = examined;
    }
    if member.is_some()
        && examined.is_some()
        && let Some(deadline) = deadline
    {
        deadline.retain_event_progress();
    }
    Ok((events, resume))
}

fn event_scope_visible(
    conn: &Connection,
    event: &Event,
    member: AgentId,
    grants: &mut HashMap<BoardId, bool>,
) -> Result<bool> {
    let scope = event.board_scope();
    if scope.is_empty() {
        return Ok(false);
    }
    for board in scope {
        let granted = match grants.entry(board) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(db::is_board_member(conn, board, member)?),
        };
        if !granted {
            return Ok(false);
        }
    }
    Ok(true)
}

fn event_page_token(
    items: &mut Vec<Event>,
    request: &PageRequest,
    resume: Option<EventPosition>,
    encode_visible: impl FnOnce(u64) -> Result<String>,
    scoped: Option<(&Continuations, Scope, StoreId)>,
) -> Result<Option<PageToken>> {
    let (seq, tag) = if items.len() > request.limit as usize {
        items.truncate(request.limit as usize);
        let Some(event) = items.last() else {
            return Ok(None);
        };
        (event.seq, event.tag)
    } else if let Some(resume) = resume {
        resume
    } else {
        return Ok(None);
    };
    let token = if let Some((scans, scope, store_id)) = scoped {
        let position = Cursor { store_id, seq, tag };
        db::encode(&scans.issue(position, position, scope)?)?
    } else {
        encode_visible(seq.0)?
    };
    Ok(Some(PageToken(token)))
}

pub(crate) fn history(
    conn: &Connection,
    board: StoreId,
    item: ItemId,
    request: &PageRequest,
) -> Result<Page<Event>> {
    history_since(conn, board, item, None, request)
}

pub(crate) fn history_since(
    conn: &Connection,
    timeline: StoreId,
    item: ItemId,
    since: Option<ActivitySince>,
    request: &PageRequest,
) -> Result<Page<Event>> {
    history_page(conn, timeline, item, since, request, false, None)
}

/// [`history_since`], newest first: `seq` descending on the same index,
/// `since` still the lower bound, and the token pages to older events.
pub(crate) fn history_newest_first(
    conn: &Connection,
    timeline: StoreId,
    item: ItemId,
    since: Option<ActivitySince>,
    request: &PageRequest,
) -> Result<Page<Event>> {
    history_page(conn, timeline, item, since, request, true, None)
}

/// The statement of [`history_page`]. Newest first orders by `seq`
/// descending; a continuation (newest first only) also bounds `seq`; a time
/// `since` also bounds `at`.
pub(crate) fn history_sql(newest_first: bool, continuation: bool, since_at: bool) -> String {
    let mut sql = String::from(
        "SELECT seq,tag,at,board_id,item_id,actor,actor_name,actor_parent,via,surface,client_session,redacted,kind,data FROM events WHERE item_id=? AND seq>? AND kind<>'owner_activity' AND NOT (kind='item_board_changed' AND json_extract(data,'$.departure')=1)",
    );
    if newest_first && continuation {
        sql.push_str(" AND seq<?");
    }
    if since_at {
        sql.push_str(" AND at>=?");
    }
    sql.push_str(if newest_first {
        " ORDER BY seq DESC LIMIT ?"
    } else {
        " ORDER BY seq LIMIT ?"
    });
    sql
}

pub(crate) fn history_page(
    conn: &Connection,
    timeline: StoreId,
    item: ItemId,
    since: Option<ActivitySince>,
    request: &PageRequest,
    newest_first: bool,
    access: Option<ScopedEventRead<'_>>,
) -> Result<Page<Event>> {
    let member = access.map(|(member, _, _)| member);
    if let Some(member) = member {
        hosted_item(conn, &ItemRef::Id(item), member)?;
    }
    let bound = since.as_ref().map(|since| match since {
        ActivitySince::Cursor(cursor) => NewestSince::Cursor(*cursor),
        ActivitySince::Timestamp(at) => NewestSince::At(at.0),
    });
    let scoped = access.map(|(member, _, scans)| {
        (
            scans,
            Scope::History(member, item, since, newest_first),
            timeline,
        )
    });
    let private = scoped
        .as_ref()
        .map(|(scans, scope, _)| scans.page_after(conn, timeline, request, scope))
        .transpose()?
        .flatten();
    let token_seq: Option<u64> = if private.is_some() {
        private
    } else if newest_first {
        newest_token(request, NewestRead::History, item, bound)?
    } else {
        token(request)?
    };
    let mut since_seq = 0;
    let mut since_at = None;
    match since {
        Some(ActivitySince::Cursor(cursor)) => {
            db::check_cursor(conn, timeline, &cursor)?;
            since_seq = cursor.seq.0;
        }
        Some(ActivitySince::Timestamp(at)) => since_at = Some(at.0),
        None => {}
    }
    let head = db::head(conn, timeline)?;
    let (mut items, resume) = read_event_rows(
        conn,
        request.limit + 1,
        member,
        false,
        newest_first,
        access.map(|(_, deadline, _)| deadline),
        |position, batch| {
            let after = if newest_first {
                since_seq
            } else {
                position.or(token_seq).unwrap_or(0).max(since_seq)
            };
            let before = newest_first.then(|| position.or(token_seq)).flatten();
            let sql = history_sql(newest_first, before.is_some(), since_at.is_some());
            let mut values: Vec<Value> = vec![item.to_string().into(), db::integer(after)?.into()];
            if let Some(before) = before {
                values.push(db::integer(before)?.into());
            }
            if let Some(at) = since_at {
                values.push(at.into());
            }
            values.push(batch.into());
            Ok((sql, values))
        },
    )?;
    if member.is_none() {
        attachments::hydrate_comment_events(conn, &mut items, None)?;
    } else {
        // A member sees no dependency count on an event card.
        for event in &mut items {
            event.body.clear_dependency_counts();
        }
    }
    let next = event_page_token(
        &mut items,
        request,
        resume,
        |seq| {
            if newest_first {
                db::encode(&newest(seq, NewestRead::History, item, bound))
            } else {
                db::encode(&seq)
            }
        },
        scoped,
    )?;
    Ok(Page {
        items,
        next,
        cursor: head,
    })
}

pub(crate) fn activity(
    conn: &Connection,
    timeline: StoreId,
    mut query: ActivityQuery,
    request: &PageRequest,
    access: Option<(AgentId, &Deadline)>,
    scans: &Continuations,
) -> Result<Page<Event>> {
    query.normalize(request).map_err(db::invalid)?;
    let member = access.map(|(member, _)| member);
    if let Some(member) = member {
        match query.scope {
            ActivityScope::AllBoards => {}
            ActivityScope::Board(board) => {
                if !db::is_board_member(conn, board, member)? {
                    return Err(StoreError::NotFound { what: "board" });
                }
            }
            ActivityScope::Item(item) => {
                hosted_item(conn, &ItemRef::Id(item), member)?;
            }
            ActivityScope::Project(project) => {
                hosted_item(conn, &ItemRef::Id(ItemId::Project(project)), member)?;
            }
        }
    }
    let scope = match member {
        Some(id) => Scope::Activity(id, query.clone()),
        None => Scope::LocalActivity(query.clone()),
    };
    let after = scans.page_after(conn, timeline, request, &scope)?;
    let after = match after {
        None if member.is_some() => token(request)?,
        None if request.after.is_some() => return Err(StoreError::SnapshotRequired),
        value => value,
    };
    let scoped = Some((scans, scope, timeline));
    let mut since_seq = 0;
    let mut since_at = None;
    match query.since {
        Some(ActivitySince::Cursor(cursor)) => {
            db::check_cursor(conn, timeline, &cursor)?;
            since_seq = cursor.seq.0;
        }
        Some(ActivitySince::Timestamp(at)) => since_at = Some(at.0),
        None => {}
    }

    let mut kinds = Vec::new();
    let include_dependencies = query.kinds.contains(&ActivityKind::Deps);
    let include_subscriber_levels = query.kinds.contains(&ActivityKind::Subscribers);
    let include_mentions = query.kinds.contains(&ActivityKind::Mentions);
    let include_waiting = query.kinds.contains(&ActivityKind::Waiting);
    let include_relations = query.kinds.contains(&ActivityKind::Relations);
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
    let head = db::head(conn, timeline)?;
    if !query.kinds.is_empty()
        && kinds.is_empty()
        && !include_dependencies
        && !include_mentions
        && !include_waiting
        && !include_relations
    {
        return Ok(Page {
            items: Vec::new(),
            next: None,
            cursor: head,
        });
    }

    let extra_filters = ActivityExtraFilters {
        dependencies: include_dependencies,
        subscription_levels: include_subscriber_levels,
        mentions: include_mentions,
        waiting: include_waiting,
        relations: include_relations,
    };
    let (mut items, resume) = read_event_rows(
        conn,
        request.limit + 1,
        member,
        false,
        true,
        access.map(|(_, deadline)| deadline),
        |position, batch| {
            activity_sql(
                &query,
                ActivityBounds {
                    after: position.or(after),
                    since_seq,
                    since_at,
                },
                &kinds,
                extra_filters,
                batch,
            )
        },
    )?;
    if member.is_none() {
        attachments::hydrate_comment_events(conn, &mut items, None)?;
    } else {
        // A member sees no dependency count on an event card.
        for event in &mut items {
            event.body.clear_dependency_counts();
        }
    }
    let next = event_page_token(&mut items, request, resume, |seq| db::encode(&seq), scoped)?;
    Ok(Page {
        items,
        next,
        cursor: head,
    })
}

/// Board-level event kinds that appear in a board's activity feed.
const BOARD_ACTIVITY_KINDS: &str =
    "('board_updated','member_joined','member_left','member_role_changed')";

#[derive(Debug, Clone, Copy, Default)]
struct ActivityExtraFilters {
    dependencies: bool,
    subscription_levels: bool,
    mentions: bool,
    waiting: bool,
    relations: bool,
}

#[derive(Debug, Clone, Copy)]
struct ActivityBounds {
    after: Option<u64>,
    since_seq: u64,
    since_at: Option<i64>,
}

fn activity_sql(
    query: &ActivityQuery,
    bounds: ActivityBounds,
    kinds: &[&str],
    extra_filters: ActivityExtraFilters,
    fetch_limit: i64,
) -> Result<(String, Vec<Value>)> {
    const PROJECTION: &str = "seq,tag,at,board_id,item_id,actor,actor_name,actor_parent,via,surface,client_session,redacted,kind,data";
    let mut sql;
    let mut values;
    let limit = |sql: &mut String, values: &mut Vec<Value>| {
        sql.push_str(" ORDER BY seq DESC LIMIT ?");
        values.push(fetch_limit.into());
    };
    match &query.scope {
        ActivityScope::AllBoards => {
            sql = format!(
                "SELECT {PROJECTION} FROM events WHERE EXISTS(SELECT 1 FROM boards b WHERE b.id=events.board_id) AND (item_id IS NOT NULL OR kind IN {BOARD_ACTIVITY_KINDS})"
            );
            values = Vec::new();
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Board(board) => {
            // Item events, plus the board events that record who may do
            // what (membership, roles) and the board's own settings.
            sql = format!(
                "SELECT {PROJECTION} FROM events WHERE board_id=? AND (item_id IS NOT NULL OR kind IN {BOARD_ACTIVITY_KINDS})"
            );
            values = vec![board.to_string().into()];
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Item(item) => {
            sql = format!(
                "SELECT {PROJECTION} FROM events WHERE item_id=? AND NOT (kind='item_board_changed' AND json_extract(data,'$.departure')=1)"
            );
            values = vec![item.to_string().into()];
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Project(project) => {
            let arm = |column: &str, index: &str| -> Result<(String, Vec<Value>)> {
                let mut arm = format!(
                    "SELECT {PROJECTION} FROM events INDEXED BY {index} WHERE {column}=? AND item_id IS NOT NULL"
                );
                let mut values = vec![project.to_string().into()];
                append_activity_filters(
                    &mut arm,
                    &mut values,
                    bounds,
                    kinds,
                    extra_filters,
                    &query.filters,
                )?;
                limit(&mut arm, &mut values);
                Ok((arm, values))
            };
            let (project_arm, mut project_values) = arm("project_id", "events_project")?;
            let (from_project_arm, from_project_values) =
                arm("from_project_id", "events_from_project")?;
            sql = format!(
                "WITH matching AS (SELECT * FROM ({project_arm}) UNION SELECT * FROM ({from_project_arm})) SELECT {PROJECTION} FROM matching ORDER BY seq DESC LIMIT ?"
            );
            project_values.extend(from_project_values);
            project_values.push(fetch_limit.into());
            values = project_values;
        }
    }
    Ok((sql, values))
}

fn append_activity_filters(
    sql: &mut String,
    values: &mut Vec<Value>,
    bounds: ActivityBounds,
    kinds: &[&str],
    extra: ActivityExtraFilters,
    filters: &board_core::ActivityFilters,
) -> Result<()> {
    sql.push_str(" AND kind<>'owner_activity'");
    sql.push_str(" AND seq>?");
    values.push(db::integer(bounds.since_seq)?.into());
    if let Some(after) = bounds.after {
        sql.push_str(" AND seq<?");
        values.push(db::integer(after)?.into());
    }
    if let Some(at) = bounds.since_at {
        sql.push_str(" AND at>=?");
        values.push(at.into());
    }
    if let Some(source) = filters.source {
        sql.push_str(" AND actor=?");
        values.push(source.to_string().into());
    }
    if let Some(boards) = &filters.boards {
        sql.push_str(" AND board_id IN (");
        sql.push_str(&vec!["?"; boards.len()].join(","));
        sql.push(')');
        values.extend(boards.iter().map(|board| Value::Text(board.to_string())));
    }
    if let Some(projects) = &filters.projects {
        sql.push_str(" AND (project_id IN (");
        sql.push_str(&vec!["?"; projects.len()].join(","));
        sql.push_str(") OR from_project_id IN (");
        sql.push_str(&vec!["?"; projects.len()].join(","));
        sql.push_str("))");
        values.extend(
            projects
                .iter()
                .map(|project| Value::Text(project.to_string())),
        );
        values.extend(
            projects
                .iter()
                .map(|project| Value::Text(project.to_string())),
        );
    }
    let dependency_filter = "(EXISTS(SELECT 1 FROM json_each(events.data,'$.changes') AS change WHERE json_extract(change.value,'$.field') IN ('dependencies','dependents')) OR EXISTS(SELECT 1 FROM json_each(events.data,'$.fields') AS field WHERE field.value='open_deps'))";
    let subscriber_filter = "EXISTS(SELECT 1 FROM json_each(events.data,'$.changes') AS change WHERE json_extract(change.value,'$.field')='subscription_level')";
    let waiting_filter = "EXISTS(SELECT 1 FROM json_each(events.data,'$.changes') AS change WHERE json_extract(change.value,'$.field')='waiting_on')";
    let relation_filter = "(kind='relations_changed' OR (kind IN ('item_moved','item_released') AND json_extract(events.data,'$.reason')='marked_duplicate'))";
    let mut extra_filters = Vec::new();
    if extra.dependencies {
        extra_filters.push(dependency_filter);
    }
    if extra.subscription_levels {
        extra_filters.push(subscriber_filter);
    }
    if extra.mentions {
        extra_filters.push("EXISTS(SELECT 1 FROM mention_events me WHERE me.seq=events.seq)");
    }
    if extra.waiting {
        extra_filters.push(waiting_filter);
    }
    if extra.relations {
        extra_filters.push(relation_filter);
    }
    if !kinds.is_empty() && !extra_filters.is_empty() {
        sql.push_str(" AND (kind IN (");
        sql.push_str(&vec!["?"; kinds.len()].join(","));
        sql.push_str(") OR ");
        sql.push_str(&extra_filters.join(" OR "));
        sql.push(')');
        values.extend(kinds.iter().map(|kind| Value::Text((*kind).into())));
    } else if !extra_filters.is_empty() {
        sql.push_str(" AND ");
        if extra_filters.len() > 1 {
            sql.push('(');
            sql.push_str(&extra_filters.join(" OR "));
            sql.push(')');
        } else {
            sql.push_str(extra_filters[0]);
        }
    } else if !kinds.is_empty() {
        sql.push_str(" AND kind IN (");
        sql.push_str(&vec!["?"; kinds.len()].join(","));
        sql.push(')');
        values.extend(kinds.iter().map(|kind| Value::Text((*kind).into())));
    }
    Ok(())
}

/// SQL for a hosted activity page: grant-first predicates using
/// `event_scope_boards`, before ORDER BY and LIMIT.
fn activity_hosted_sql(
    query: &ActivityQuery,
    bounds: ActivityBounds,
    kinds: &[&str],
    extra_filters: ActivityExtraFilters,
    fetch_limit: i64,
    member: AgentId,
) -> Result<(String, Vec<Value>)> {
    const PROJECTION: &str = "seq,tag,at,board_id,item_id,actor,\
        actor_name,actor_parent,via,surface,client_session,\
        redacted,kind,data";
    let mut sql;
    let mut values;
    let limit = |sql: &mut String, values: &mut Vec<Value>| {
        sql.push_str(" ORDER BY seq DESC LIMIT ?");
        values.push(fetch_limit.into());
    };
    match &query.scope {
        ActivityScope::AllBoards => {
            sql = format!(
                "SELECT {PROJECTION} FROM events \
                 WHERE (item_id IS NOT NULL \
                 OR kind IN {BOARD_ACTIVITY_KINDS}) \
                 AND events.seq IN (\
                 SELECT esb.seq \
                 FROM board_members bm \
                 JOIN event_scope_boards esb \
                 ON esb.board_id=bm.board_id \
                 WHERE bm.agent_id=?)"
            );
            values = vec![member.to_string().into()];
            sql.push_str(ESB_NOT_EXISTS);
            values.push(member.to_string().into());
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Board(board) => {
            sql = format!(
                "SELECT {PROJECTION} FROM events \
                 WHERE board_id=? \
                 AND (item_id IS NOT NULL \
                 OR kind IN {BOARD_ACTIVITY_KINDS})"
            );
            values = vec![board.to_string().into()];
            bind_grant_first(&mut sql, &mut values, member);
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Item(item) => {
            sql = format!(
                "SELECT {PROJECTION} FROM events WHERE item_id=? \
                 AND NOT (kind='item_board_changed' \
                 AND json_extract(data,'$.departure')=1)"
            );
            values = vec![item.to_string().into()];
            bind_grant_first(&mut sql, &mut values, member);
            append_activity_filters(
                &mut sql,
                &mut values,
                bounds,
                kinds,
                extra_filters,
                &query.filters,
            )?;
            limit(&mut sql, &mut values);
        }
        ActivityScope::Project(project) => {
            let arm = |column: &str, index: &str| -> Result<(String, Vec<Value>)> {
                let mut arm = format!(
                    "SELECT {PROJECTION} FROM events \
                     INDEXED BY {index} \
                     WHERE {column}=? AND item_id IS NOT NULL"
                );
                let mut values = vec![project.to_string().into()];
                bind_grant_first(&mut arm, &mut values, member);
                append_activity_filters(
                    &mut arm,
                    &mut values,
                    bounds,
                    kinds,
                    extra_filters,
                    &query.filters,
                )?;
                arm.push_str(" ORDER BY seq DESC LIMIT ?");
                values.push(fetch_limit.into());
                Ok((arm, values))
            };
            let (project_arm, mut pv) = arm("project_id", "events_project")?;
            let (from_arm, fv) = arm("from_project_id", "events_from_project")?;
            sql = format!(
                "WITH matching AS (\
                 SELECT * FROM ({project_arm}) \
                 UNION SELECT * FROM ({from_arm})) \
                 SELECT {PROJECTION} FROM matching \
                 ORDER BY seq DESC LIMIT ?"
            );
            pv.extend(fv);
            pv.push(fetch_limit.into());
            values = pv;
        }
    }
    Ok((sql, values))
}

/// Returns a deterministic sentinel that matches no stored agent.
fn nil_agent_id() -> Result<AgentId> {
    "agt_00000000000000000000000000"
        .parse()
        .map_err(db::invalid)
}

/// Two-phase candidate-first scan for hosted activity.
/// Phase 1 reads candidate seqs from the event index without a
/// grant check. Phase 2 loads event rows for those exact seqs and
/// applies per-row grant checks. Position advances on every window
/// so a dense range of withheld events does not stall the scan.
fn activity_hosted_scan(
    conn: &Connection,
    limit: u32,
    member: AgentId,
    query: &ActivityQuery,
    bounds: ActivityBounds,
    (kinds, extra_filters): (&[&str], ActivityExtraFilters),
    deadline: &Deadline,
) -> Result<(Vec<Event>, Option<EventPosition>)> {
    const PROJECTION: &str = "seq,tag,at,board_id,item_id,actor,\
        actor_name,actor_parent,via,surface,client_session,\
        redacted,kind,data";
    let ActivityBounds {
        after,
        since_seq,
        since_at,
    } = bounds;
    let mut position: Option<u64> = after;
    let mut examined: Option<EventPosition> = None;
    let mut events: Vec<Event> = Vec::new();
    let mut grants: HashMap<BoardId, bool> = HashMap::new();
    let scan = (|| -> Result<()> {
        loop {
            deadline.check(Step::EventScan, conn)?;
            // Phase 1: candidate seqs for this window (no grant filter).
            let mut cand_vals: Vec<Value> = Vec::new();
            let mut cand_direct: Option<Vec<(i64, u32)>> = None;
            let cand_sql: String = match &query.scope {
                ActivityScope::AllBoards => {
                    let mut s = String::from(
                        "SELECT DISTINCT esb.seq, e.tag FROM board_members bm \
                         JOIN event_scope_boards esb \
                         ON esb.board_id=bm.board_id \
                         JOIN events e ON e.seq=esb.seq \
                         WHERE bm.agent_id=?",
                    );
                    cand_vals.push(member.to_string().into());
                    if since_seq > 0 {
                        s.push_str(" AND esb.seq>?");
                        cand_vals.push(db::integer(since_seq)?.into());
                    }
                    if let Some(pos) = position {
                        s.push_str(" AND esb.seq<?");
                        cand_vals.push(db::integer(pos)?.into());
                    }
                    s.push_str(" ORDER BY esb.seq DESC LIMIT ?");
                    cand_vals.push(SCAN_WINDOW.into());
                    s
                }
                ActivityScope::Board(board) => {
                    let mut s = String::from("SELECT seq, tag FROM events WHERE board_id=?");
                    cand_vals.push(board.to_string().into());
                    if since_seq > 0 {
                        s.push_str(" AND seq>?");
                        cand_vals.push(db::integer(since_seq)?.into());
                    }
                    if let Some(pos) = position {
                        s.push_str(" AND seq<?");
                        cand_vals.push(db::integer(pos)?.into());
                    }
                    s.push_str(" ORDER BY seq DESC LIMIT ?");
                    cand_vals.push(SCAN_WINDOW.into());
                    s
                }
                ActivityScope::Item(item) => {
                    let mut s = String::from(
                        "SELECT seq, tag FROM events WHERE item_id=? \
                         AND NOT (kind='item_board_changed' \
                         AND json_extract(data,'$.departure')=1) \
                         AND EXISTS(SELECT 1 FROM event_scope_boards esb \
                         JOIN board_members bm ON bm.board_id=esb.board_id \
                         AND bm.agent_id=? WHERE esb.seq=events.seq)",
                    );
                    cand_vals.push(item.to_string().into());
                    cand_vals.push(member.to_string().into());
                    if since_seq > 0 {
                        s.push_str(" AND seq>?");
                        cand_vals.push(db::integer(since_seq)?.into());
                    }
                    if let Some(pos) = position {
                        s.push_str(" AND seq<?");
                        cand_vals.push(db::integer(pos)?.into());
                    }
                    s.push_str(" ORDER BY seq DESC LIMIT ?");
                    cand_vals.push(SCAN_WINDOW.into());
                    s
                }
                ActivityScope::Project(project) => {
                    let pid = project.to_string();
                    let ms = member.to_string();
                    let esb_pred = " AND EXISTS(SELECT 1 FROM event_scope_boards esb \
                                   JOIN board_members bm ON bm.board_id=esb.board_id \
                                   AND bm.agent_id=? WHERE esb.seq=events.seq)";
                    let mut qa = format!(
                        "SELECT seq, tag FROM events \
                         WHERE project_id=? AND item_id IS NOT NULL{esb_pred}"
                    );
                    let mut va: Vec<Value> = vec![pid.clone().into(), ms.clone().into()];
                    let mut qb = format!(
                        "SELECT seq, tag FROM events \
                         WHERE from_project_id=? AND item_id IS NOT NULL{esb_pred}"
                    );
                    let mut vb: Vec<Value> = vec![pid.into(), ms.into()];
                    if since_seq > 0 {
                        qa.push_str(" AND seq>?");
                        va.push(db::integer(since_seq)?.into());
                        qb.push_str(" AND seq>?");
                        vb.push(db::integer(since_seq)?.into());
                    }
                    if let Some(pos) = position {
                        qa.push_str(" AND seq<?");
                        va.push(db::integer(pos)?.into());
                        qb.push_str(" AND seq<?");
                        vb.push(db::integer(pos)?.into());
                    }
                    qa.push_str(" ORDER BY seq DESC LIMIT ?");
                    va.push(SCAN_WINDOW.into());
                    qb.push_str(" ORDER BY seq DESC LIMIT ?");
                    vb.push(SCAN_WINDOW.into());
                    let run_q = |sql: &str, vals: Vec<Value>| -> Result<Vec<(i64, u32)>> {
                        conn.prepare_cached(sql)
                            .map_err(db::error)?
                            .query_map(rusqlite::params_from_iter(vals), |r| {
                                Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
                            })
                            .map_err(db::error)?
                            .collect::<rusqlite::Result<_>>()
                            .map_err(db::error)
                    };
                    let ra = run_q(&qa, va)?;
                    let rb = run_q(&qb, vb)?;
                    let window_cap = usize::try_from(SCAN_WINDOW).map_err(db::invalid)?;
                    let mut merged: Vec<(i64, u32)> = Vec::with_capacity(window_cap);
                    let (mut ia, mut ib) = (0usize, 0usize);
                    while merged.len() < window_cap {
                        match (ra.get(ia), rb.get(ib)) {
                            (None, None) => break,
                            (Some(a), None) => {
                                merged.push(*a);
                                ia += 1;
                            }
                            (Some(a), Some(b)) if a.0 == b.0 => {
                                merged.push(*a);
                                ia += 1;
                                ib += 1;
                            }
                            (Some(a), Some(b)) if a.0 > b.0 => {
                                merged.push(*a);
                                ia += 1;
                            }
                            (None | Some(_), Some(b)) => {
                                merged.push(*b);
                                ib += 1;
                            }
                        }
                    }
                    cand_direct = Some(merged);
                    String::new()
                }
            };
            let cand_rows: Vec<(i64, u32)> = if let Some(rows) = cand_direct {
                rows
            } else {
                conn.prepare_cached(&cand_sql)
                    .map_err(db::error)?
                    .query_map(rusqlite::params_from_iter(cand_vals), |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
                    })
                    .map_err(db::error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db::error)?
            };
            let Some(&(min_cand_i64, min_tag)) = cand_rows.iter().min_by_key(|(seq, _)| *seq)
            else {
                return Ok(());
            };
            let cand_count = cand_rows.len();
            let cand_seqs: Vec<i64> = cand_rows.into_iter().map(|(seq, _)| seq).collect();
            let min_cand = u64::try_from(min_cand_i64).map_err(db::invalid)?;
            // Phase 2: load event rows for the exact candidate seqs.
            let (scope_pred, mut all_vals) = match &query.scope {
                ActivityScope::AllBoards => (
                    format!("item_id IS NOT NULL OR kind IN {BOARD_ACTIVITY_KINDS}"),
                    Vec::<Value>::new(),
                ),
                ActivityScope::Board(board) => (
                    format!(
                        "board_id=? AND (item_id IS NOT NULL \
                         OR kind IN {BOARD_ACTIVITY_KINDS})"
                    ),
                    vec![board.to_string().into()],
                ),
                ActivityScope::Item(item) => (
                    "item_id=? AND NOT (kind='item_board_changed' \
                     AND json_extract(data,'$.departure')=1)"
                        .to_owned(),
                    vec![item.to_string().into()],
                ),
                ActivityScope::Project(project) => (
                    "(project_id=? OR from_project_id=?) \
                     AND item_id IS NOT NULL"
                        .to_owned(),
                    vec![project.to_string().into(), project.to_string().into()],
                ),
            };
            let mut filter_sql = String::new();
            let mut filter_vals: Vec<Value> = Vec::new();
            append_activity_filters(
                &mut filter_sql,
                &mut filter_vals,
                ActivityBounds {
                    after: None,
                    since_seq,
                    since_at,
                },
                kinds,
                extra_filters,
                &query.filters,
            )?;
            let ph = vec!["?"; cand_count].join(",");
            let inner = format!(
                "SELECT {PROJECTION} FROM events \
                 WHERE ({scope_pred}){filter_sql} AND seq IN ({ph})"
            );
            all_vals.extend(filter_vals);
            all_vals.extend(cand_seqs.into_iter().map(Value::Integer));
            bind_event_member(&mut all_vals, member);
            let sql = format!(
                "SELECT * FROM ({inner}) AS events \
                 WHERE 1{EVENT_MEMBER_PREDICATE} ORDER BY seq DESC"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
            for row in stmt
                .query_map(rusqlite::params_from_iter(all_vals.iter()), |r| {
                    event_row(r)
                })
                .map_err(db::error)?
            {
                deadline.check(Step::EventScan, conn)?;
                let mut ev = event(row.map_err(db::error)?)?;
                let ev_pos = (ev.seq, ev.tag);
                if !event_scope_visible(conn, &ev, member, &mut grants)? {
                    examined = Some(ev_pos);
                    continue;
                }
                attachments::hydrate_comment_events(
                    conn,
                    std::slice::from_mut(&mut ev),
                    Some(member),
                )?;
                events.push(ev);
                examined = Some(ev_pos);
                if events.len() == limit as usize {
                    return Ok(());
                }
            }
            // Advance to window minimum only after the full window is processed.
            examined = Some((Seq(min_cand), EventTag(min_tag)));
            position = Some(min_cand);
            if i64::try_from(cand_count).unwrap_or(i64::MAX) < SCAN_WINDOW {
                return Ok(());
            }
        }
    })();
    let mut resume = None;
    if let Err(error) = scan {
        let error = deadline.explain(error);
        if examined.is_none() || !matches!(error, StoreError::QueryBudget(_)) {
            return Err(error);
        }
        resume = examined;
    }
    if examined.is_some() {
        deadline.retain_event_progress();
    }
    Ok((events, resume))
}

/// Returns the most recent event readable by `member` in `scope`,
/// independent of paging position or applied filters.
/// Used as the cursor so it stays monotonic across pages.
fn activity_hosted_head(
    conn: &Connection,
    scope: ActivityScope,
    member: AgentId,
    timeline: StoreId,
) -> Result<Cursor> {
    // For AllBoards: single ESB-indexed query finding the highest
    // fully-visible event across the member's boards.
    if matches!(scope, ActivityScope::AllBoards) {
        let ms = member.to_string();
        let row: Option<(i64, u32)> = conn
            .prepare_cached(
                "SELECT esb.seq, e.tag \
                 FROM board_members bm \
                 JOIN event_scope_boards esb ON esb.board_id=bm.board_id \
                 JOIN events e ON e.seq=esb.seq \
                 WHERE bm.agent_id=? \
                 AND e.kind<>'owner_activity' \
                 AND (e.item_id IS NOT NULL OR e.kind IN \
                 ('board_updated','member_joined',\
                 'member_left','member_role_changed')) \
                 AND NOT EXISTS(\
                 SELECT 1 FROM event_scope_boards u \
                 WHERE u.seq=esb.seq AND u.board_id NOT IN (\
                 SELECT board_id FROM board_members WHERE agent_id=?)) \
                 ORDER BY esb.seq DESC LIMIT 1",
            )
            .map_err(db::error)?
            .query_row(rusqlite::params![&ms, &ms], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
            })
            .optional()
            .map_err(db::error)?;
        return match row {
            Some((seq, tag)) => Ok(Cursor {
                store_id: timeline,
                seq: Seq(u64::try_from(seq).map_err(db::invalid)?),
                tag: EventTag(tag),
            }),
            None => Ok(Cursor::start(timeline)),
        };
    }
    let head_q = ActivityQuery {
        scope,
        kinds: Vec::new(),
        since: None,
        filters: board_core::ActivityFilters::default(),
    };
    let no_extra = ActivityExtraFilters {
        dependencies: false,
        subscription_levels: false,
        mentions: false,
        waiting: false,
        relations: false,
    };
    let (window, mut values) = activity_hosted_sql(
        &head_q,
        ActivityBounds {
            after: None,
            since_seq: 0,
            since_at: None,
        },
        &[],
        no_extra,
        10,
        member,
    )?;
    bind_event_member(&mut values, member);
    values.push(1i64.into());
    let sql = format!(
        "SELECT seq,tag FROM ({window}) AS events \
         WHERE 1{EVENT_MEMBER_PREDICATE} ORDER BY seq DESC LIMIT ?"
    );
    conn.query_row(&sql, rusqlite::params_from_iter(values), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, u32>(1)?))
    })
    .optional()
    .map_err(db::error)?
    .map(|(seq, tag)| -> Result<Cursor> {
        let seq = u64::try_from(seq).map_err(db::invalid)?;
        Ok(Cursor {
            store_id: timeline,
            seq: Seq(seq),
            tag: EventTag(tag),
        })
    })
    .transpose()
    .map(|opt| opt.unwrap_or_else(|| Cursor::start(timeline)))
}

pub(crate) fn activity_hosted(
    conn: &Connection,
    timeline: StoreId,
    request: &board_store::HostedActivityRequest,
    page: &PageRequest,
    deadline: &Deadline,
    scans: &Continuations,
) -> Result<Page<Event>> {
    let member = request.member;

    // Resolve source in-tx with shared-board check.
    // An agent that shares no board with the member maps to a
    // deterministic sentinel that matches no stored event.
    let source = match &request.source {
        None => None,
        Some(src) => {
            let resolved = match src {
                board_core::AgentLookup::Id(id) => {
                    let ms = member.to_string();
                    let is = id.to_string();
                    let shared: bool = conn
                        .query_row(
                            "SELECT EXISTS(\
                             SELECT 1 FROM board_members bm1 \
                             JOIN board_members bm2 \
                             ON bm1.board_id=bm2.board_id \
                             WHERE bm1.agent_id=? \
                             AND bm2.agent_id=?) OR ?=?",
                            rusqlite::params![ms, is, ms, is],
                            |r| r.get(0),
                        )
                        .map_err(db::error)?;
                    if shared { Some(*id) } else { None }
                }
                board_core::AgentLookup::Name(name) => conn
                    .query_row(
                        "SELECT a.id FROM agents a \
                         WHERE a.name=? COLLATE NOCASE \
                         AND (a.id=? OR EXISTS(\
                         SELECT 1 FROM board_members bm1 \
                         JOIN board_members bm2 \
                         ON bm1.board_id=bm2.board_id \
                         WHERE bm1.agent_id=? \
                         AND bm2.agent_id=a.id))",
                        rusqlite::params![name.as_str(), member.to_string(), member.to_string(),],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(db::error)?
                    .map(|s| s.parse().map_err(db::invalid))
                    .transpose()?,
            };
            Some(match resolved {
                Some(id) => id,
                None => nil_agent_id()?,
            })
        }
    };

    // Resolve filter boards in-tx: single query joined with
    // board_members so ungranted refs return NotFound.
    let filter_boards: Option<Vec<board_core::BoardId>> = request
        .filter_boards
        .as_deref()
        .map(|refs| -> Result<Vec<board_core::BoardId>> {
            if refs.is_empty() {
                return Ok(Vec::new());
            }
            let mut id_strs: Vec<String> = Vec::new();
            let mut slug_strs: Vec<String> = Vec::new();
            for r in refs {
                match r {
                    board_core::BoardRef::Id(id) => {
                        id_strs.push(id.to_string());
                    }
                    board_core::BoardRef::Slug(s) => {
                        slug_strs.push(s.to_string());
                    }
                }
            }
            let mut sql = String::from(
                "SELECT b.id,b.slug FROM boards b \
                 JOIN board_members bm \
                 ON bm.board_id=b.id AND bm.agent_id=? \
                 WHERE (",
            );
            let mut vals: Vec<Value> = vec![member.to_string().into()];
            let mut parts: Vec<&str> = Vec::new();
            for s in &id_strs {
                parts.push("b.id=?");
                vals.push(s.clone().into());
            }
            for s in &slug_strs {
                parts.push("lower(b.slug)=lower(?)");
                vals.push(s.clone().into());
            }
            sql.push_str(&parts.join(" OR "));
            sql.push(')');
            if !slug_strs.is_empty() {
                // Return ba.slug so slug_map keys on the alias slug.
                sql.push_str(
                    " UNION ALL SELECT b.id,ba.slug \
                     FROM board_aliases ba \
                     JOIN boards b ON b.id=ba.board_id \
                     JOIN board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=? \
                     WHERE (",
                );
                vals.push(member.to_string().into());
                let alias_parts: Vec<&str> = vec!["lower(ba.slug)=lower(?)"; slug_strs.len()];
                sql.push_str(&alias_parts.join(" OR "));
                for s in &slug_strs {
                    vals.push(s.clone().into());
                }
                sql.push(')');
            }
            let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
            let mut id_map: HashMap<String, board_core::BoardId> = HashMap::new();
            let mut slug_map: HashMap<String, board_core::BoardId> = HashMap::new();
            for row in stmt
                .query_map(rusqlite::params_from_iter(vals), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(db::error)?
            {
                let (raw_id, slug) = row.map_err(db::error)?;
                let bid = raw_id.parse::<board_core::BoardId>().map_err(db::invalid)?;
                id_map.insert(raw_id, bid);
                slug_map.entry(slug.to_ascii_lowercase()).or_insert(bid);
            }
            refs.iter()
                .map(|r| match r {
                    board_core::BoardRef::Id(id) => id_map
                        .get(&id.to_string())
                        .copied()
                        .ok_or(StoreError::NotFound { what: "board" }),
                    board_core::BoardRef::Slug(s) => slug_map
                        .get(&s.as_str().to_ascii_lowercase())
                        .copied()
                        .ok_or(StoreError::NotFound { what: "board" }),
                })
                .collect()
        })
        .transpose()?;

    // Resolve filter projects in-tx with membership check.
    // A Task ref returns Invalid; an ungranted ref returns NotFound.
    let filter_projects: Option<Vec<board_core::ProjectId>> = request
        .filter_projects
        .as_deref()
        .map(|refs| -> Result<Vec<board_core::ProjectId>> {
            if refs.is_empty() {
                return Ok(Vec::new());
            }
            let mut result = Vec::with_capacity(refs.len());
            // Collect refs by type for batched queries.
            let mut project_ids: Vec<board_core::ProjectId> = Vec::new();
            let mut num_refs: Vec<(usize, &BoardRef, u64)> = Vec::new();
            let mut key_refs_v: Vec<(usize, &BoardRef, &board_core::ItemKey)> = Vec::new();
            for (i, r) in refs.iter().enumerate() {
                match r {
                    board_core::ItemRef::Id(board_core::ItemId::Task(_)) => {
                        return Err(StoreError::Invalid(
                            "expected a project item reference".to_owned(),
                        ));
                    }
                    board_core::ItemRef::Id(board_core::ItemId::Project(pid)) => {
                        project_ids.push(*pid);
                    }
                    board_core::ItemRef::Number(b, n) => {
                        num_refs.push((i, b, *n));
                    }
                    board_core::ItemRef::Key(b, k) => {
                        key_refs_v.push((i, b, k));
                    }
                }
            }
            // Batch-query granted project items by ID.
            let granted_ids: std::collections::HashSet<board_core::ProjectId> =
                if project_ids.is_empty() {
                    std::collections::HashSet::new()
                } else {
                    let ph: String = project_ids
                        .iter()
                        .map(|_| "?")
                        .collect::<Vec<_>>()
                        .join(",");
                    let sql = format!(
                        "SELECT i.id FROM items i \
                     JOIN board_members bm \
                     ON bm.board_id=i.board_id AND bm.agent_id=? \
                     WHERE i.kind='project' AND i.id IN ({ph})"
                    );
                    let mut vals: Vec<Value> = vec![member.to_string().into()];
                    for pid in &project_ids {
                        vals.push(pid.to_string().into());
                    }
                    let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
                    stmt.query_map(rusqlite::params_from_iter(vals), |r| r.get::<_, String>(0))
                        .map_err(db::error)?
                        .map(|r| {
                            r.map_err(db::error)?
                                .parse::<board_core::ProjectId>()
                                .map_err(db::invalid)
                        })
                        .collect::<Result<_>>()?
                };
            // Resolve board slugs (including board_aliases) in one query
            // joined with board_members so ungranted slugs return NotFound.
            let mut slug_to_bid: HashMap<String, String> = HashMap::new();
            let proj_slugs: Vec<String> = num_refs
                .iter()
                .map(|(_, b, _)| *b)
                .chain(key_refs_v.iter().map(|(_, b, _)| *b))
                .filter_map(|b| match b {
                    BoardRef::Slug(s) => Some(s.to_string()),
                    BoardRef::Id(_) => None,
                })
                .collect();
            if !proj_slugs.is_empty() {
                let mut preds: Vec<&str> = Vec::with_capacity(proj_slugs.len());
                let mut vals: Vec<Value> = vec![member.to_string().into()];
                for s in &proj_slugs {
                    preds.push("lower(b.slug)=lower(?)");
                    vals.push(s.clone().into());
                }
                let mut alias_preds: Vec<&str> = Vec::with_capacity(proj_slugs.len());
                vals.push(member.to_string().into());
                for s in &proj_slugs {
                    alias_preds.push("lower(ba.slug)=lower(?)");
                    vals.push(s.clone().into());
                }
                let c_main = preds.join(" OR ");
                let c_alias = alias_preds.join(" OR ");
                let sql = format!(
                    "SELECT b.id,b.slug FROM boards b \
                     JOIN board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=? \
                     WHERE ({c_main}) \
                     UNION ALL \
                     SELECT b.id,ba.slug FROM board_aliases ba \
                     JOIN boards b ON b.id=ba.board_id \
                     JOIN board_members bm \
                     ON bm.board_id=b.id AND bm.agent_id=? \
                     WHERE ({c_alias})"
                );
                let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
                for row in stmt
                    .query_map(rusqlite::params_from_iter(vals), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(db::error)?
                {
                    let (bid, slug) = row.map_err(db::error)?;
                    let _ = bid.parse::<board_core::BoardId>().map_err(db::invalid)?;
                    slug_to_bid.entry(slug.to_ascii_lowercase()).or_insert(bid);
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
            // Batch Number refs: items directly + moved aliases,
            // each joined with board_members for the grant check.
            let mut num_bid: HashMap<(String, i64), ItemId> = HashMap::new();
            if !num_refs.is_empty() {
                let mut pd: Vec<&str> = Vec::new();
                let mut pa: Vec<&str> = Vec::new();
                let mut vd: Vec<Value> = vec![member.to_string().into()];
                let mut va: Vec<Value> = vec![member.to_string().into(), member.to_string().into()];
                for (_, board, num) in &num_refs {
                    let n =
                        i64::try_from(*num).map_err(|_| StoreError::NotFound { what: "item" })?;
                    let bid = resolve_bid(board)?;
                    pd.push("(b.id=? AND i.number=?)");
                    vd.push(bid.clone().into());
                    vd.push(n.into());
                    pa.push("(b.id=? AND a.number=?)");
                    va.push(bid.into());
                    va.push(n.into());
                }
                let cd = pd.join(" OR ");
                let ca = pa.join(" OR ");
                let sql = format!(
                    "SELECT i.id,b.id,i.number \
                     FROM items i \
                     JOIN boards b ON b.id=i.board_id \
                     JOIN board_members bm \
                     ON bm.board_id=i.board_id \
                     AND bm.agent_id=? \
                     WHERE ({cd}) \
                     UNION ALL \
                     SELECT i2.id,b.id,a.number \
                     FROM item_aliases a \
                     JOIN boards b ON b.id=a.board_id \
                     JOIN items i2 ON i2.id=a.item_id \
                     JOIN board_members bm_a \
                     ON bm_a.board_id=a.board_id \
                     AND bm_a.agent_id=? \
                     JOIN board_members bm_i \
                     ON bm_i.board_id=i2.board_id \
                     AND bm_i.agent_id=? \
                     WHERE ({ca})"
                );
                vd.extend(va);
                let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
                for row in stmt
                    .query_map(rusqlite::params_from_iter(vd.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    })
                    .map_err(db::error)?
                {
                    let (raw, bid, n) = row.map_err(db::error)?;
                    let iid = raw.parse::<ItemId>().map_err(db::invalid)?;
                    num_bid.insert((bid, n), iid);
                }
            }
            // Batch Key refs: items directly + key aliases,
            // each joined with board_members for the grant check.
            let mut key_bid: HashMap<(String, String), ItemId> = HashMap::new();
            if !key_refs_v.is_empty() {
                let mut pd: Vec<&str> = Vec::new();
                let mut pa: Vec<&str> = Vec::new();
                let mut vd: Vec<Value> = vec![member.to_string().into()];
                let mut va: Vec<Value> = vec![member.to_string().into(), member.to_string().into()];
                for (_, board, key) in &key_refs_v {
                    let ks = key.as_str().to_owned();
                    let bid = resolve_bid(board)?;
                    pd.push("(b.id=? AND i.key=?)");
                    vd.push(bid.clone().into());
                    vd.push(ks.clone().into());
                    pa.push("(b.id=? AND a.key=?)");
                    va.push(bid.into());
                    va.push(ks.into());
                }
                let cd = pd.join(" OR ");
                let ca = pa.join(" OR ");
                let sql = format!(
                    "SELECT i.id,b.id,i.key \
                     FROM items i \
                     JOIN boards b ON b.id=i.board_id \
                     JOIN board_members bm \
                     ON bm.board_id=i.board_id \
                     AND bm.agent_id=? \
                     WHERE ({cd}) \
                     UNION ALL \
                     SELECT i2.id,b.id,a.key \
                     FROM item_key_aliases a \
                     JOIN boards b ON b.id=a.board_id \
                     JOIN items i2 ON i2.id=a.item_id \
                     JOIN board_members bm_a \
                     ON bm_a.board_id=a.board_id \
                     AND bm_a.agent_id=? \
                     JOIN board_members bm_i \
                     ON bm_i.board_id=i2.board_id \
                     AND bm_i.agent_id=? \
                     WHERE ({ca})"
                );
                vd.extend(va);
                let mut stmt = conn.prepare_cached(&sql).map_err(db::error)?;
                for row in stmt
                    .query_map(rusqlite::params_from_iter(vd.iter()), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(db::error)?
                {
                    let (raw, bid, k) = row.map_err(db::error)?;
                    let iid = raw.parse::<ItemId>().map_err(db::invalid)?;
                    key_bid.insert((bid, k), iid);
                }
            }
            // Build result in original ref order.
            for r in refs {
                match r {
                    board_core::ItemRef::Id(board_core::ItemId::Project(pid)) => {
                        if granted_ids.contains(pid) {
                            result.push(*pid);
                        } else {
                            return Err(StoreError::NotFound { what: "item" });
                        }
                    }
                    board_core::ItemRef::Id(board_core::ItemId::Task(_)) => unreachable!(),
                    board_core::ItemRef::Number(board, num) => {
                        let n = i64::try_from(*num)
                            .map_err(|_| StoreError::NotFound { what: "item" })?;
                        let bid = resolve_bid(board)?;
                        let iid = num_bid
                            .get(&(bid, n))
                            .copied()
                            .ok_or(StoreError::NotFound { what: "item" })?;
                        match iid {
                            ItemId::Project(pid) => {
                                result.push(pid);
                            }
                            ItemId::Task(_) => {
                                return Err(StoreError::Invalid(
                                    "expected a project item \
                                     reference"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    board_core::ItemRef::Key(board, key) => {
                        let k = key.as_str().to_owned();
                        let bid = resolve_bid(board)?;
                        let iid = key_bid
                            .get(&(bid, k))
                            .copied()
                            .ok_or(StoreError::NotFound { what: "item" })?;
                        match iid {
                            ItemId::Project(pid) => {
                                result.push(pid);
                            }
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
        kinds: request.kinds.clone(),
        since: request.since,
        filters: board_core::ActivityFilters {
            viewer: request.viewer,
            source,
            boards: filter_boards,
            projects: filter_projects,
        },
    };
    query.normalize(page).map_err(db::invalid)?;

    match &query.scope {
        ActivityScope::AllBoards => {}
        ActivityScope::Board(board) => {
            let board = *board;
            if !db::is_board_member(conn, board, member)? {
                return Err(StoreError::NotFound { what: "board" });
            }
        }
        ActivityScope::Item(item_id) => {
            hosted_item(conn, &ItemRef::Id(*item_id), member)?;
        }
        ActivityScope::Project(project) => {
            hosted_item(
                conn,
                &ItemRef::Id(board_core::ItemId::Project(*project)),
                member,
            )?;
        }
    }

    let scope = Scope::Activity(member, query.clone());
    let after = scans.page_after(conn, timeline, page, &scope)?;
    let after = match after {
        None => token(page)?,
        value => value,
    };
    let scoped = Some((scans, scope, timeline));

    let mut since_seq = 0u64;
    let mut since_at: Option<i64> = None;
    match query.since.as_ref() {
        Some(ActivitySince::Cursor(c)) => {
            db::check_cursor(conn, timeline, c)?;
            since_seq = c.seq.0;
        }
        Some(ActivitySince::Timestamp(at)) => {
            since_at = Some(at.0);
        }
        None => {}
    }

    let mut kinds = Vec::new();
    let include_dependencies = query.kinds.contains(&ActivityKind::Deps);
    let include_subscriber_levels = query.kinds.contains(&ActivityKind::Subscribers);
    let include_mentions = query.kinds.contains(&ActivityKind::Mentions);
    let include_waiting = query.kinds.contains(&ActivityKind::Waiting);
    let include_relations = query.kinds.contains(&ActivityKind::Relations);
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

    let head = activity_hosted_head(conn, query.scope, member, timeline)?;

    if !query.kinds.is_empty()
        && kinds.is_empty()
        && !include_dependencies
        && !include_mentions
        && !include_waiting
        && !include_relations
    {
        return Ok(Page {
            items: Vec::new(),
            next: None,
            cursor: head,
        });
    }

    let extra_filters = ActivityExtraFilters {
        dependencies: include_dependencies,
        subscription_levels: include_subscriber_levels,
        mentions: include_mentions,
        waiting: include_waiting,
        relations: include_relations,
    };

    let (mut items, resume) = activity_hosted_scan(
        conn,
        page.limit + 1,
        member,
        &query,
        ActivityBounds {
            after,
            since_seq,
            since_at,
        },
        (&kinds, extra_filters),
        deadline,
    )?;

    for event in &mut items {
        event.body.clear_dependency_counts();
    }

    let next = event_page_token(&mut items, page, resume, |seq| db::encode(&seq), scoped)?;
    Ok(Page {
        items,
        next,
        cursor: head,
    })
}

pub(crate) fn description_revision(
    conn: &Connection,
    timeline: StoreId,
    item: ItemId,
    revision: u64,
) -> Result<Snapshot<DescriptionRevision>> {
    let revision_i64 = db::integer(revision)?;
    let row = conn
        .query_row(
            "SELECT text,author,at FROM item_description_revisions WHERE item=? AND revision=?",
            rusqlite::params![item.to_string(), revision_i64],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound {
            what: "description revision",
        })?;
    let previous_text = if let Some(previous) = revision.checked_sub(1) {
        conn.query_row(
            "SELECT text FROM item_description_revisions WHERE item=? AND revision=?",
            rusqlite::params![item.to_string(), db::integer(previous)?],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(db::error)?
    } else {
        None
    };
    let author = row
        .1
        .map(|author| {
            let id: board_core::AgentId = author.parse().map_err(db::invalid)?;
            db::one::<board_core::Agent>(conn, "agents", id, "agent")
                .map(|agent| AgentRef::from(&agent))
        })
        .transpose()?;
    Ok(Snapshot {
        value: DescriptionRevision {
            item,
            revision,
            text: row.0,
            author,
            at: Timestamp(row.2),
            previous_text,
        },
        cursor: db::head(conn, timeline)?,
    })
}

/// Reads retry metadata on a pooled snapshot without resolving domain refs.
pub(crate) fn lookup_idempotency(
    conn: &Connection,
    agent: board_core::AgentId,
    key: &board_core::IdempotencyKey,
    method: &str,
    fingerprint: &board_core::Fingerprint,
    now: Timestamp,
) -> Result<Option<board_store::StoredResult>> {
    if crate::wiki::is_write_method(method) {
        return Ok(None);
    }
    let row = conn.query_row(
        "SELECT method,fingerprint,result,cursor,inbox_cursor,created_at FROM idempotency WHERE agent=? AND key=? AND created_at>=?",
        rusqlite::params![agent.to_string(), key.as_str(), now.0.saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, i64>(5)?)),
    ).optional().map_err(db::error)?;
    let Some((stored_method, stored_fingerprint, value, cursor, inbox_cursor, created_at)) = row
    else {
        return Ok(None);
    };
    if stored_method != method || stored_fingerprint != fingerprint.to_string() {
        return Err(StoreError::Conflict(
            board_core::ConflictReason::IdempotencyKeyReused,
        ));
    }
    Ok(Some(board_store::StoredResult {
        erasure: None,
        value: db::decode_replayed_result(&stored_method, &value)?,
        cursor: cursor.parse().map_err(db::invalid)?,
        inbox_cursor: inbox_cursor
            .map(|c| c.parse().map_err(db::invalid))
            .transpose()?,
        created_at: Timestamp(created_at),
    }))
}

/// Reads the method of a live idempotency row without decoding its result.
pub(crate) fn idempotency_method(
    conn: &Connection,
    agent: board_core::AgentId,
    key: &board_core::IdempotencyKey,
    now: Timestamp,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT method FROM idempotency WHERE agent=? AND key=? AND created_at>=?",
        rusqlite::params![
            agent.to_string(),
            key.as_str(),
            now.0
                .saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)
        ],
        |row| row.get(0),
    )
    .optional()
    .map_err(db::error)
}

pub(crate) fn label(conn: &Connection, board: BoardId, reference: &LabelRef) -> Result<LabelId> {
    let (column, value) = match reference {
        LabelRef::Id(id) => ("id", id.to_string()),
        LabelRef::Name(name) => ("name_fold", name.fold()),
    };
    let id: Option<String> = conn
        .query_row(
            &format!("SELECT id FROM labels WHERE board_id=? AND {column}=?"),
            rusqlite::params![board.to_string(), value],
            |r| r.get(0),
        )
        .optional()
        .map_err(db::error)?;
    id.ok_or(StoreError::NotFound {
        what: "label; run board label create",
    })?
    .parse()
    .map_err(db::invalid)
}
pub(crate) fn labels(
    conn: &Connection,
    store: StoreId,
    board: BoardId,
    request: &PageRequest,
) -> Result<Page<Label>> {
    let _: Board = db::one(conn, "boards", board, "board")?;
    let (name, id): (String, String) = token(request)?.unwrap_or_default();
    let rows = db::rows(
        conn,
        "SELECT data FROM labels WHERE board_id=? AND (name_fold,id)>(?,?) ORDER BY name_fold,id LIMIT ?",
        vec![
            board.to_string().into(),
            name.into(),
            id.into(),
            i64::from(request.limit + 1).into(),
        ],
    )?;
    page(rows, request, db::head(conn, store)?, |l: &Label| {
        (l.name.fold(), l.id.to_string())
    })
}

/// One row a `find_items` scan read: the card's JSON and status category,
/// and the columns its sort key and title criterion need.
struct FoundRow {
    card: String,
    category: String,
    board: String,
    number: i64,
    title: String,
    unowned: bool,
    active_at: i64,
    id: String,
    /// The criteria a title-driven scan checks per row instead of in `WHERE`
    /// (so every row it reads counts against the budget); true otherwise.
    filtered_in: bool,
}

/// Where a `find_items` page stops: the pass (with `prefer_board`) and the
/// sort key of the last row.
type FindPosition = (Option<FindPass>, FindKey);

/// A `find_items` sort key, as its page token encodes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
enum FindKey {
    /// Rank sort: `(board, number)`.
    Rank(BoardId, u64),
    /// Activity sort: `(unowned, owner activity, id)`.
    Activity(bool, i64, String),
    Waiting(i64, String),
}

/// The pass of a `prefer_board` search: the preferred board's items, then the
/// other boards' in `(board, number)` order, as two index ranges (the boards
/// before it and after it) so no pass steps over the preferred board's rows.
/// A token names its pass, so the next page resumes in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
enum FindPass {
    Preferred,
    Before,
    After,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum FindRank {
    Item,
    Member,
    Recipient,
}

impl FindRank {
    pub(crate) fn after(self) -> &'static str {
        match self {
            Self::Recipient => " AND (w.board_id,w.item_number)>(?,?)",
            Self::Item | Self::Member => " AND (i.board_id,i.number)>(?,?)",
        }
    }

    pub(crate) fn order(self) -> &'static str {
        match self {
            Self::Item => " ORDER BY i.board_id,i.number LIMIT ?",
            Self::Member => " ORDER BY bm.board_id,i.number LIMIT ?",
            Self::Recipient => " ORDER BY w.board_id,w.item_number LIMIT ?",
        }
    }
}

/// Finds items across boards (`find_items`).
///
/// A driving source (an indexed criterion, the pull-request selector, or every
/// item in `(board, number)` order) feeds the other criteria as SQL filters;
/// the title criterion is matched in Rust ([`board_core::TitleQuery::matches`],
/// the one definition) on rows streamed in the page's order. A title search
/// reads at most [`board_core::limits::TITLE_SCAN_BUDGET`] rows per request:
/// when it stops there, the page holds what matched so far and its token
/// resumes after the last row read. With `prefer_board`, the preferred board's
/// items come first, in a pass of their own, then every other board's.
pub(crate) fn find_items(
    conn: &Connection,
    timeline: StoreId,
    query: &FindItemsQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    query.validate()?;
    let (base, base_values, rank) = find_source(query, member)?;
    let (board_key, number_key) = match rank {
        FindRank::Recipient => (" AND w.board_id", " AND w.item_number>?"),
        FindRank::Item | FindRank::Member => (" AND i.board_id", " AND i.number>?"),
    };
    if let Some((board, member)) = query.prefer_board.zip(member) {
        db::require_board_member(conn, board, member)?;
    }
    let activity_sort = query.sort == ItemSort::Activity;
    let waiting_sort = query.sort == ItemSort::Waiting;
    let limit = usize::try_from(request.limit).map_err(db::invalid)?;
    let title = query.search.title.as_ref();
    let budget = title.map(|_| board_core::limits::TITLE_SCAN_BUDGET);
    // Which passes run, and where the token resumes.
    let passes: &[Option<FindPass>] = if query.prefer_board.is_some() {
        &[
            Some(FindPass::Preferred),
            Some(FindPass::Before),
            Some(FindPass::After),
        ]
    } else {
        &[None]
    };
    let mut after: Option<FindPosition> = if query.prefer_board.is_some() {
        token::<(FindPass, BoardId, u64)>(request)?
            .map(|(pass, board, number)| (Some(pass), FindKey::Rank(board, number)))
    } else if activity_sort {
        token::<(bool, i64, String)>(request)?
            .map(|(unowned, at, id)| (None, FindKey::Activity(unowned, at, id)))
    } else if waiting_sort {
        token::<(i64, String)>(request)?.map(|(since, id)| (None, FindKey::Waiting(since, id)))
    } else {
        token::<(BoardId, u64)>(request)?
            .map(|(board, number)| (None, FindKey::Rank(board, number)))
    };
    let mut cards: Vec<(ItemCard, Option<FindPass>, i64)> = Vec::new();
    let mut scanned = 0_usize;
    let mut last_read: Option<FindPosition> = None;
    let mut stopped_on_budget = false;
    'passes: for &pass in passes {
        let resume = match &after {
            Some((token_pass, _)) if *token_pass > pass => continue,
            Some((token_pass, key)) if *token_pass == pass => Some(key.clone()),
            _ => None,
        };
        after = None;
        let mut sql = base.clone();
        let mut values = base_values.clone();
        // Each pass and its resume point in a form SQLite runs as one range of
        // the (board_id, number) index, so a resumed page never re-reads the
        // rows before its token (which the title budget would not count).
        match (pass.zip(query.prefer_board), resume) {
            (_, Some(FindKey::Activity(unowned, at, id))) => {
                sql.push_str(
                    " AND ((i.owner_active_at IS NULL),COALESCE(i.owner_active_at,9223372036854775807),i.id)>(?,?,?)",
                );
                values.extend([unowned.into(), at.into(), id.into()]);
            }
            (_, Some(FindKey::Waiting(since, id))) => {
                sql.push_str(" AND (w.since,w.item_id)>(?,?)");
                values.extend([since.into(), id.into()]);
            }
            (Some((FindPass::Preferred, board)), resume) => {
                sql.push_str(board_key);
                sql.push_str("=?");
                values.push(board.to_string().into());
                if let Some(FindKey::Rank(_, number)) = resume {
                    sql.push_str(number_key);
                    values.push(db::integer(number)?.into());
                }
            }
            (Some((FindPass::Before, board)), resume) => {
                if let Some(FindKey::Rank(after, number)) = resume {
                    sql.push_str(rank.after());
                    values.extend([after.to_string().into(), db::integer(number)?.into()]);
                }
                sql.push_str(board_key);
                sql.push_str("<?");
                values.push(board.to_string().into());
            }
            // Resuming after the preferred board, the token's board is past it.
            (Some((FindPass::After, board)), None) => {
                sql.push_str(board_key);
                sql.push_str(">?");
                values.push(board.to_string().into());
            }
            (_, Some(FindKey::Rank(board, number))) => {
                sql.push_str(rank.after());
                values.extend([board.to_string().into(), db::integer(number)?.into()]);
            }
            (None, None) => {}
        }
        if activity_sort {
            sql.push_str(" ORDER BY (i.owner_active_at IS NULL),COALESCE(i.owner_active_at,9223372036854775807),i.id LIMIT ?");
        } else if waiting_sort {
            sql.push_str(" ORDER BY w.since,w.item_id LIMIT ?");
        } else {
            sql.push_str(rank.order());
        }
        // Without a title every row matches, so a pass reads only what the
        // page still needs; a title search reads up to the rest of its budget.
        let wanted = match budget {
            Some(budget) => budget - scanned,
            None => limit + 1 - cards.len(),
        };
        values.push(i64::try_from(wanted).map_err(db::invalid)?.into());
        let mut statement = conn.prepare(&sql).map_err(db::error)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(values))
            .map_err(db::error)?;
        while let Some(row) = rows.next().map_err(db::error)? {
            let found = FoundRow {
                card: row.get(0).map_err(db::error)?,
                category: row.get(1).map_err(db::error)?,
                board: row.get(2).map_err(db::error)?,
                number: row.get(3).map_err(db::error)?,
                title: row.get(4).map_err(db::error)?,
                unowned: row.get(5).map_err(db::error)?,
                active_at: row.get(6).map_err(db::error)?,
                id: row.get(7).map_err(db::error)?,
                filtered_in: row.get(8).map_err(db::error)?,
            };
            scanned += 1;
            let key = if activity_sort {
                FindKey::Activity(found.unowned, found.active_at, found.id.clone())
            } else if waiting_sort {
                FindKey::Waiting(found.active_at, found.id.clone())
            } else {
                FindKey::Rank(
                    found.board.parse().map_err(db::invalid)?,
                    u64::try_from(found.number).map_err(db::invalid)?,
                )
            };
            last_read = Some((pass, key));
            if found.filtered_in && title.is_none_or(|title| title.matches(&found.title)) {
                let mut card: ItemCard = db::decode(&found.card)?;
                card.status_category = Some(
                    serde_json::from_value(serde_json::Value::String(found.category))
                        .map_err(db::json_error)?,
                );
                cards.push((card, pass, found.active_at));
                if cards.len() > limit {
                    break 'passes;
                }
            }
            if budget.is_some_and(|budget| scanned >= budget) {
                stopped_on_budget = true;
                break 'passes;
            }
        }
    }
    let next_key = if cards.len() > limit {
        cards.truncate(limit);
        cards.last().map(|(card, pass, sort_at)| {
            let key = if activity_sort {
                FindKey::Activity(
                    card.owner_liveness_at().is_none(),
                    card.owner_liveness_at().map_or(i64::MAX, |at| at.0),
                    card.id.to_string(),
                )
            } else if waiting_sort {
                FindKey::Waiting(*sort_at, card.id.to_string())
            } else {
                FindKey::Rank(card.board_id, card.number)
            };
            (*pass, key)
        })
    } else if stopped_on_budget {
        last_read
    } else {
        None
    };
    let next = next_key
        .map(|(pass, key)| match (pass, key) {
            (Some(pass), FindKey::Rank(board, number)) => db::encode(&(pass, board, number)),
            (_, key) => db::encode(&key),
        })
        .transpose()?
        .map(PageToken);
    let mut items: Vec<_> = cards.into_iter().map(|(card, _, _)| card).collect();
    crate::milestones::project_milestones(conn, &mut items)?;
    if let Some(member) = member {
        redact_card_links(conn, &mut items, member)?;
    }
    Ok(Page {
        items,
        next,
        cursor: db::head(conn, timeline)?,
    })
}

/// The `find_items` driving source and every SQL criterion, without the
/// keyset, order or limit. A title with no indexed criterion reads every
/// item in `(board, number)` order. Waiting order uses the wait start index.
/// Rank order uses the recipient index only when `waiting_on` is the sole
/// indexed criterion. The ninth column says whether a row passes the
/// criteria not already in `WHERE`.
pub(crate) fn find_source(
    query: &FindItemsQuery,
    member: Option<AgentId>,
) -> Result<(String, Vec<Value>, FindRank)> {
    let mut rank = FindRank::Item;
    let stale = query.active_before;
    let activity_sort = query.sort == ItemSort::Activity;
    let search = &query.search;
    let card = "SELECT i.card,(SELECT category FROM statuses WHERE id=i.status_id),i.board_id,i.number,i.title,(i.owner_active_at IS NULL),COALESCE(i.owner_active_at,9223372036854775807),i.id";
    let mut values: Vec<Value> = Vec::new();
    let mut owner_state_index = false;
    // A title alone drives nothing: it is matched on the rows another source reads.
    let mut indexed_search = ItemSearch {
        title: None,
        ..search.clone()
    };
    if stale.is_none()
        && query.selector.is_none()
        && indexed_search.is_empty()
        && search.title.is_some()
    {
        // A title with no indexed criterion: every item, read in (board,
        // number) order from the unique index. Its owner state and kind are
        // a column, not a filter, so every row read is returned and counted
        // against the title budget; owned projects match as with any other
        // criterion.
        let mut filter = String::from("1");
        if query.owner_state.is_some() {
            filter.push_str(" AND EXISTS(SELECT 1 FROM agents a WHERE a.id=i.owner AND a.state=?)");
        }
        if query.kind.is_some() {
            filter.push_str(" AND i.kind=?");
        }
        let mut values: Vec<Value> = Vec::new();
        if let Some(owner_state) = query.owner_state {
            values.push(db::enum_text(&owner_state)?.into());
        }
        if let Some(kind) = query.kind {
            values.push(db::enum_text(&kind)?.into());
        }
        if let Some(member) = member {
            values.push(member.to_string().into());
            let sql = format!(
                "{card},({filter}) FROM board_members bm INDEXED BY board_members_agent CROSS JOIN items i ON i.board_id=bm.board_id WHERE bm.agent_id=?"
            );
            return Ok((sql, values, FindRank::Member));
        }
        return Ok((
            format!("{card},({filter}) FROM items i WHERE 1=1"),
            values,
            rank,
        ));
    }
    let card = format!("{card},1");
    let card = card.as_str();
    let mut sql = if query.sort == ItemSort::Waiting {
        let waiting_on = search
            .waiting_on
            .ok_or_else(|| StoreError::Invalid("sort waiting requires waiting_on".into()))?;
        values.push(waiting_on.to_string().into());
        "SELECT i.card,(SELECT category FROM statuses WHERE id=i.status_id),i.board_id,i.number,i.title,0,w.since,i.id,1 \
         FROM item_waits w INDEXED BY item_waits_active_agent_since \
         CROSS JOIN items i ON i.id=w.item_id \
         WHERE w.agent_id=? AND w.state='active'"
            .to_owned()
    } else if let Some(stale) = stale {
        values.push(stale.0.into());
        format!(
            "{card} FROM items i INDEXED BY items_activity WHERE i.kind='task' AND i.owner IS NOT NULL AND (i.owner_active_at IS NULL)=0 AND COALESCE(i.owner_active_at,9223372036854775807)<?"
        )
    } else if query.sort == ItemSort::Rank
        && query.selector.is_none()
        && query.owner_state.is_none()
        && indexed_search
            == (ItemSearch {
                waiting_on: search.waiting_on,
                ..ItemSearch::default()
            })
        && let Some(agent) = indexed_search.waiting_on.take()
    {
        rank = FindRank::Recipient;
        values.push(agent.to_string().into());
        format!(
            "{card} FROM item_waits w INDEXED BY item_waits_active_agent_rank \
             CROSS JOIN items i ON i.id=w.item_id \
             WHERE w.agent_id=? AND w.state='active'"
        )
    } else if query.selector.is_none() && !indexed_search.is_empty() {
        // A search matches unowned tasks and projects too, whatever the
        // order; its own index keeps the matched set small to sort.
        search_source(&indexed_search, card, &mut values)?
    } else if query.selector.is_none() && activity_sort {
        format!(
            "{card} FROM items i INDEXED BY items_activity WHERE i.kind='task' AND i.owner IS NOT NULL"
        )
    } else if query.selector.is_none() && query.owner_state.is_some() {
        owner_state_index = true;
        format!(
            "{card} FROM items i INDEXED BY items_owner_activity WHERE i.kind='task' AND i.owner IS NOT NULL"
        )
    } else {
        format!("{card} FROM items i WHERE 1=1")
    };
    if query.sort == ItemSort::Waiting
        && let Some(cutoff) = stale
    {
        sql.push_str(" AND i.kind='task' AND i.owner IS NOT NULL AND i.owner_active_at<?");
        values.push(cutoff.0.into());
    }
    append_find_selector(query, &mut sql, &mut values);
    if let Some(owner_state) = query.owner_state {
        if owner_state_index {
            sql.push_str(" AND i.owner IN (SELECT id FROM agents WHERE state=?)");
        } else {
            sql.push_str(" AND EXISTS(SELECT 1 FROM agents a WHERE a.id=i.owner AND a.state=?)");
        }
        values.push(db::enum_text(&owner_state)?.into());
    }
    append_search_filters(&indexed_search, &mut sql, &mut values)?;
    if let Some(kind) = query.kind {
        sql.push_str(" AND i.kind=?");
        values.push(db::enum_text(&kind)?.into());
    }
    if let Some(member) = member {
        sql.push_str(" AND EXISTS(SELECT 1 FROM board_members m WHERE m.board_id=i.board_id AND m.agent_id=?)");
        values.push(member.to_string().into());
    }
    Ok((sql, values, rank))
}

/// Lists current mentions by save time, deduplicating repeated occurrences in
/// one source and keyset-paging by `(created_at, item, start)`.
///
/// The page is cut inside the CTE (keyset, order and limit over the agent's
/// own occurrences) before anything is joined, and who saved a source comes
/// from a row per source: a comment's author, or `mention_sources` for a title
/// or description. Nothing reads the event log.
pub(crate) fn mentions_of(
    conn: &Connection,
    timeline: StoreId,
    agent: board_core::AgentId,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<MentionListItem>> {
    let after: Option<(i64, String, i64, String, String)> = token(request)?;
    let mut values: Vec<Value> = vec![agent.to_string().into()];
    let mut sql = String::from(
        "WITH page AS (\
           SELECT item,source_kind,source_id,MIN(start) AS start,MAX(created_at) AS created_at \
           FROM mentions INDEXED BY mentions_agent_created WHERE agent=?",
    );
    if let Some(member) = member {
        sql.push_str(" AND EXISTS(SELECT 1 FROM items i JOIN board_members m ON m.board_id=i.board_id WHERE i.id=mentions.item AND m.agent_id=?)");
        values.push(member.to_string().into());
    }
    sql.push_str(" GROUP BY item,source_kind,source_id");
    if let Some((at, item, start, source_kind, source_id)) = after {
        sql.push_str(
            " HAVING (MAX(created_at)<? OR (MAX(created_at)=? AND (item,MIN(start),source_kind,source_id)>(?,?,?,?)))",
        );
        values.extend([
            at.into(),
            at.into(),
            item.into(),
            start.into(),
            source_kind.into(),
            source_id.into(),
        ]);
    }
    sql.push_str(
        " ORDER BY created_at DESC,item,start,source_kind,source_id LIMIT ?\
         ) \
         SELECT i.card,i.id,s.category,src.source_kind,src.source_id,src.start,src.created_at,a.data \
         FROM page src JOIN items i ON i.id=src.item \
         JOIN statuses s ON s.id=i.status_id \
         LEFT JOIN comments c ON c.id=src.source_id AND src.source_kind='comment' \
         LEFT JOIN mention_sources ms ON ms.item=src.item AND ms.source_kind=src.source_kind \
         LEFT JOIN agents a ON a.id=COALESCE(c.author,ms.saved_by) \
         ORDER BY src.created_at DESC,src.item,src.start,src.source_kind,src.source_id",
    );
    values.push(i64::from(request.limit + 1).into());
    let mut statement = conn.prepare(&sql).map_err(db::error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(db::error)?;
    let limit = usize::try_from(request.limit).map_err(db::invalid)?;
    let mut items = Vec::new();
    let mut last_key = None;
    let mut more = false;
    for (index, row) in rows.enumerate() {
        let (card_data, item_id, category, source_kind, source_id, start, at, agent_data) =
            row.map_err(db::error)?;
        if index == limit {
            more = true;
            break;
        }
        last_key = Some((at, item_id, start, source_kind.clone(), source_id.clone()));
        // A source saved by no agent (the local administrator) has no
        // `mentioned_by`; it is skipped, and the page still advances past it.
        let Some(agent_data) = agent_data else {
            continue;
        };
        let mut item: ItemCard = db::decode(&card_data)?;
        item.status_category = Some(
            serde_json::from_value(serde_json::Value::String(category)).map_err(db::json_error)?,
        );
        let source = match source_kind.as_str() {
            "title" => MentionSource::Title,
            "description" => MentionSource::Description,
            "comment" => MentionSource::Comment {
                comment_id: source_id.parse::<CommentId>().map_err(db::invalid)?,
            },
            _ => return Err(StoreError::Internal("invalid mention source".into())),
        };
        let agent: board_core::Agent = db::decode(&agent_data)?;
        items.push(MentionListItem {
            item,
            source,
            mentioned_by: AgentRef::from(&agent),
            at: Timestamp(at),
        });
    }
    crate::milestones::project_milestones(conn, items.iter_mut().map(|row| &mut row.item))?;
    if let Some(member) = member {
        redact_card_links(conn, items.iter_mut().map(|row| &mut row.item), member)?;
    }
    let next = if more {
        last_key
            .map(|key| db::encode(&key).map(PageToken))
            .transpose()?
    } else {
        None
    };
    Ok(Page {
        items,
        next,
        cursor: db::head(conn, timeline)?,
    })
}

/// The indexed source for a waited-on agent, field, link, owner, subscriber,
/// mentioned agent or category search; `search` is not empty.
fn search_source(search: &ItemSearch, card: &str, values: &mut Vec<Value>) -> Result<String> {
    if let Some(waiting_on) = search.waiting_on {
        values.push(waiting_on.to_string().into());
        return Ok(format!(
            "{card} FROM (SELECT DISTINCT item_id FROM item_waits INDEXED BY item_waits_active_agent_since WHERE agent_id=? AND state='active') w CROSS JOIN items i ON i.id=w.item_id WHERE 1=1"
        ));
    }
    if let Some(field) = search.fields.first() {
        values.extend([
            field.key.as_str().to_owned().into(),
            field.value.as_str().to_owned().into(),
        ]);
        return Ok(format!(
            "{card} FROM item_fields f INDEXED BY item_fields_lookup CROSS JOIN items i ON i.id=f.item WHERE f.key=? AND f.value=?"
        ));
    }
    if let Some(link) = &search.link {
        values.extend([
            link.kind.as_str().to_owned().into(),
            link.target.as_str().to_owned().into(),
        ]);
        return Ok(format!(
            "{card} FROM item_links l INDEXED BY item_links_target CROSS JOIN items i ON i.id=l.item_id WHERE l.kind=? AND l.target=?"
        ));
    }
    if let Some(owner) = search.owner {
        values.push(owner.to_string().into());
        return Ok(format!(
            "{card} FROM items i INDEXED BY items_owner_board_number WHERE i.owner=?"
        ));
    }
    if let Some(subscriber) = search.subscriber {
        values.push(subscriber.to_string().into());
        return Ok(format!(
            "{card} FROM item_subscribers sub INDEXED BY item_subscribers_agent CROSS JOIN items i ON i.id=sub.item WHERE sub.agent=?"
        ));
    }
    if let Some(mentioned) = search.mentioned {
        values.push(mentioned.to_string().into());
        return Ok(format!(
            "{card} FROM (SELECT DISTINCT item FROM mentions INDEXED BY mentions_agent_created WHERE agent=?) mentioned CROSS JOIN items i ON i.id=mentioned.item"
        ));
    }
    let category = search.category.ok_or_else(|| {
        StoreError::Invalid("find_items search requires at least one criterion".into())
    })?;
    values.push(db::enum_text(&category)?.into());
    Ok(format!(
        "{card} FROM statuses s INDEXED BY statuses_category CROSS JOIN items i INDEXED BY items_column ON i.status_id=s.id WHERE s.category=?"
    ))
}

/// Every search criterion as an AND filter (the driving one repeats
/// harmlessly).
fn append_search_filters(
    search: &ItemSearch,
    sql: &mut String,
    values: &mut Vec<Value>,
) -> Result<()> {
    for field in &search.fields {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_fields f2 WHERE f2.item=i.id AND f2.key=? AND f2.value=?)",
        );
        values.extend([
            field.key.as_str().to_owned().into(),
            field.value.as_str().to_owned().into(),
        ]);
    }
    if let Some(link) = &search.link {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_links l2 WHERE l2.item_id=i.id AND l2.kind=? AND l2.target=?)",
        );
        values.extend([
            link.kind.as_str().to_owned().into(),
            link.target.as_str().to_owned().into(),
        ]);
    }
    if let Some(owner) = search.owner {
        sql.push_str(" AND i.owner=?");
        values.push(owner.to_string().into());
    }
    if let Some(subscriber) = search.subscriber {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_subscribers sub2 WHERE sub2.item=i.id AND sub2.agent=?)",
        );
        values.push(subscriber.to_string().into());
    }
    if let Some(mentioned) = search.mentioned {
        sql.push_str(" AND EXISTS(SELECT 1 FROM mentions m2 WHERE m2.item=i.id AND m2.agent=?)");
        values.push(mentioned.to_string().into());
    }
    if let Some(waiting_on) = search.waiting_on {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM item_waits w2 INDEXED BY item_waits_active_item WHERE w2.item_id=i.id AND w2.agent_id=? AND w2.state='active')",
        );
        values.push(waiting_on.to_string().into());
    }
    if let Some(category) = search.category {
        sql.push_str(" AND i.status_id IN (SELECT id FROM statuses WHERE category=?)");
        values.push(db::enum_text(&category)?.into());
    }
    Ok(())
}

fn append_find_selector(query: &FindItemsQuery, sql: &mut String, values: &mut Vec<Value>) {
    let Some(selector) = query.selector.as_ref() else {
        return;
    };
    sql.push_str(" AND i.id IN (SELECT item FROM item_pull_requests WHERE owner=? AND repo=?");
    match selector {
        FindItemsSelector::PullRequest(reference) => {
            sql.push_str(" AND number=?");
            values.extend([
                reference.owner().to_owned().into(),
                reference.repo().to_owned().into(),
                i64::from(reference.number()).into(),
            ]);
        }
        FindItemsSelector::Repo(repo) => {
            values.extend([
                repo.owner().to_owned().into(),
                repo.repo().to_owned().into(),
            ]);
        }
    }
    sql.push(')');
}

/// The activity feed's SQL and bind values for `query` with no extra
/// filters, exposed through [`crate::test_support`] so the integration tests
/// can check its query plan. Not API. Built only with `test-support`.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn activity_sql_without_extra_filters(
    query: &ActivityQuery,
    after: Option<u64>,
    since_seq: u64,
    since_at: Option<i64>,
    kinds: &[&str],
    fetch_limit: u32,
) -> Result<(String, Vec<Value>)> {
    activity_sql(
        query,
        ActivityBounds {
            after,
            since_seq,
            since_at,
        },
        kinds,
        ActivityExtraFilters::default(),
        i64::from(fetch_limit),
    )
}
