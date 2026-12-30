use board_core::{
    AgentId, AgentRef, BoardId, BoardRole, BoardSlug, DescriptionRevision, ItemCard, ItemDetail,
    ItemId, ItemKind, ItemRef, ItemSort, ItemTitle, OwnerFilter, PageRequest, ResolvedRef,
    StatusId, StoreId, Timestamp, input::ItemQuery,
};
use board_store::{BoardColumn, BoardView, Snapshot, StoreError};

use super::{Query, cards, deps, load, relations, subscribers};
use crate::store::{
    Conn, Result,
    db::{col, enum_text, head, integer, invalid, item_json, json_error, unsigned},
    ops::{labels, page, statuses, token},
};

/// An item id from its id, board number or board key. A moved task keeps
/// its old number and key on the board it left.
pub(in crate::store) fn resolve_item(
    c: &mut Conn<'_, '_>,
    reference: &ItemRef,
    member: Option<AgentId>,
) -> Result<ItemId> {
    let board = |c: &mut Conn<'_, '_>, board| match member {
        Some(member) => crate::store::hosted::board(c, board, member),
        None => crate::store::ops::resolve_board(c, board),
    };
    // One statement each, so a concurrent move cannot fall between lookups.
    let row = match reference {
        ItemRef::Id(id) => {
            let item: ItemDetail = c.data("items", id, "item")?;
            if let Some(member) = member {
                crate::store::ops::require_member(c, item.card.board_id, member).map_err(hidden)?;
            }
            return Ok(*id);
        }
        ItemRef::Number(reference, number) => {
            let board = board(c, reference)?.to_string();
            c.row(
                "SELECT COALESCE((SELECT id FROM @.items WHERE board_id=$1 AND number=$2),\
                 (SELECT item_id FROM @.item_aliases WHERE board_id=$1 AND number=$2))",
                &[&board, &integer(*number)?],
            )?
        }
        ItemRef::Key(reference, key) => {
            let board = board(c, reference)?.to_string();
            c.row(
                "SELECT COALESCE((SELECT id FROM @.items WHERE board_id=$1 AND key=$2),\
                 (SELECT item_id FROM @.item_key_aliases WHERE board_id=$1 AND key=$2))",
                &[&board, &key.as_str()],
            )?
        }
    };
    let id: ItemId = col::<Option<&str>>(&row, 0)?
        .ok_or(StoreError::NotFound { what: "item" })?
        .parse()
        .map_err(invalid)?;
    // A number or key alias can name an item on another board.
    if let Some(member) = member {
        let item: ItemDetail = c.data("items", id, "item")?;
        crate::store::ops::require_member(c, item.card.board_id, member).map_err(hidden)?;
    }
    Ok(id)
}

/// An item for a board member: the reference resolves for the member and
/// the item's own board is one of theirs. Any refusal reads as a missing item.
pub(in crate::store) fn member_item(
    c: &mut Conn<'_, '_>,
    reference: &ItemRef,
    member: AgentId,
) -> Result<ItemId> {
    resolve_item(c, reference, Some(member)).map_err(hidden)
}

/// An absent item or board, a refused grant or a reference that cannot name
/// an item reads as a missing item; any other error (the database, a retry)
/// is kept.
pub(super) fn hidden(error: StoreError) -> StoreError {
    match error {
        StoreError::NotFound { .. }
        | StoreError::Invalid(_)
        | StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what: "item" }
        }
        error => error,
    }
}

/// Display fields for a resolved reference: board, slug, number, kind,
/// title, status category and role. Returns `None` when the item is absent or
/// the member's board grant does not cover it.
fn ref_display(
    c: &mut Conn<'_, '_>,
    id: ItemId,
    member: Option<AgentId>,
) -> Result<Option<board_core::RefItem>> {
    let row = c.opt(
        "SELECT i.board_id,b.slug,i.number,i.kind,i.title,s.category, \
                jsonb_build_object('icon',i.card::jsonb->'icon','color',i.card::jsonb->'color')::text, \
                COALESCE(to_json(s.role)::text, 'null') \
         FROM @.items i \
         JOIN @.statuses s ON s.id=i.status_id \
         JOIN @.boards b ON b.id=i.board_id \
         WHERE i.id=$1 \
           AND ($2::text IS NULL OR EXISTS(\
             SELECT 1 FROM @.board_members m \
             WHERE m.board_id=i.board_id AND m.agent_id=$2))",
        &[&id.to_string(), &member.map(|m| m.to_string())],
    )?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(board_core::RefItem {
        appearance: crate::store::db::decode(col(&row, 6)?)?,
        id,
        board_id: col::<&str>(&row, 0)?.parse().map_err(invalid)?,
        board_slug: col::<&str>(&row, 1)?
            .parse::<BoardSlug>()
            .map_err(invalid)?,
        number: unsigned(col::<i64>(&row, 2)?)?,
        kind: serde_json::from_value(serde_json::Value::String(col(&row, 3)?))
            .map_err(json_error)?,
        title: ItemTitle::parse(col::<&str>(&row, 4)?).map_err(invalid)?,
        status_category: serde_json::from_value(serde_json::Value::String(col(&row, 5)?))
            .map_err(json_error)?,
        status_role: crate::store::db::decode(col(&row, 7)?)?,
    }))
}

/// Resolves a batch of item references from one snapshot. Deduplicates by
/// reference text; unknown, unparseable and inaccessible references are
/// silently skipped. An empty batch or one exceeding the limit is invalid.
pub(in crate::store) fn resolve_items(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    refs: &[String],
    member: Option<AgentId>,
) -> Result<Snapshot<Vec<ResolvedRef>>> {
    if refs.is_empty() || refs.len() > board_core::limits::MAX_RESOLVE_REFS {
        return Err(invalid(if refs.is_empty() {
            "at least one reference is required"
        } else {
            "too many references"
        }));
    }
    let mut seen = std::collections::HashSet::new();
    let deduped: Vec<&String> = refs.iter().filter(|r| seen.insert(*r)).collect();
    let mut result = Vec::new();
    for reference in deduped {
        let parsed: ItemRef = match ItemRef::parse_with_default(reference, None) {
            Ok(ItemRef::Number(_, number)) if i64::try_from(number).is_err() => continue,
            Ok(r) => r,
            Err(_) => continue,
        };
        let id = match &parsed {
            ItemRef::Id(id) => *id,
            _ => match resolve_item(c, &parsed, member) {
                Ok(id) => id,
                Err(StoreError::NotFound { .. } | StoreError::Invalid(_)) => continue,
                Err(e) => return Err(e),
            },
        };
        if let Some(item) = ref_display(c, id, member)? {
            result.push(ResolvedRef {
                reference: reference.clone(),
                item,
            });
        }
    }
    Ok(Snapshot {
        value: result,
        cursor: head(c, store)?,
    })
}

/// A list for a board member, with its status, parent and project
/// references resolved for that member.
pub(in crate::store) fn member_list(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (mut q, refs, member): (ItemQuery, board_store::ItemListRefs, AgentId),
    request: &PageRequest,
) -> Result<board_core::Page<ItemCard>> {
    crate::store::hosted::board(c, &board_core::BoardRef::Id(q.board), member)?;
    if let Some(status) = refs.status {
        q.status = Some(crate::store::ops::resolve_status(
            c, q.board, q.kind, &status,
        )?);
    }
    if let Some(parent) = refs.parent.or(q.parent.map(|id| ItemRef::Id(id.into()))) {
        let ItemId::Task(id) = member_item(c, &parent, member)? else {
            return Err(invalid("expected a task reference"));
        };
        q.parent = Some(id);
    }
    if let Some(project) = refs.project.or(q.project.map(|id| ItemRef::Id(id.into()))) {
        let ItemId::Project(id) = member_item(c, &project, member)? else {
            return Err(invalid("expected a project item reference"));
        };
        q.project = Some(id);
    }
    let mut page = list_items(c, store, (&q, Some(member)), request)?;
    relations::redact(c, &mut page.items, member)?;
    Ok(page)
}

/// A board view for a member: a card names a canonical on one of the
/// member's boards only.
pub(in crate::store) fn member_board_view(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (board, kind, per_status): (BoardId, ItemKind, u32),
    member: AgentId,
) -> Result<BoardView> {
    crate::store::hosted::board(c, &board_core::BoardRef::Id(board), member)?;
    let mut view = board_view(c, store, board, kind, per_status, Some(member))?;
    let cards = view.columns.iter_mut().flat_map(|column| &mut column.items);
    relations::redact(c, cards, member)?;
    Ok(view)
}

/// The agents that the title and the description of an item mention, the
/// title first, each source in text order.
fn item_mentions(c: &mut Conn<'_, '_>, id: ItemId) -> Result<Vec<board_core::ItemMention>> {
    c.rows(
        "SELECT m.source_kind,a.data,m.start,m.len FROM @.mentions m \
         JOIN @.agents a ON a.id=m.agent WHERE m.item=$1 AND m.source_kind IN ('title','description') \
         ORDER BY CASE m.source_kind WHEN 'title' THEN 0 ELSE 1 END,m.start",
        &[&id.to_string()],
    )?
    .iter()
    .map(|row| {
        let source = match col::<&str>(row, 0)? {
            "title" => board_core::MentionSource::Title,
            "description" => board_core::MentionSource::Description,
            _ => return Err(StoreError::Internal("invalid item mention source".into())),
        };
        let agent: board_core::Agent = crate::store::db::decode(col(row, 1)?)?;
        Ok(board_core::ItemMention {
            source,
            agent: AgentRef::from(&agent),
            start: usize::try_from(col::<i64>(row, 2)?).map_err(invalid)?,
            len: usize::try_from(col::<i64>(row, 3)?).map_err(invalid)?,
        })
    })
    .collect()
}

/// An item, its subscriptions, relations and dependencies. A hosted reader
/// must be a member of its board, and sees the related tasks of its boards
/// only.
pub(in crate::store) fn item_snapshot(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    id: ItemId,
    member: Option<AgentId>,
) -> Result<Snapshot<ItemDetail>> {
    let mut detail = load(c, id, "item")?;
    if let Some(member) = member {
        crate::store::ops::require_member(c, detail.card.board_id, member).map_err(hidden)?;
    }
    detail.mentions = item_mentions(c, id)?;
    detail.active_waits = super::waits::active_wait_views(c, id)?;
    detail.subscribers = subscribers(c, id)?;
    relations::relations(c, &mut detail, member)?;
    deps::read(c, &mut detail, member)?;
    Ok(Snapshot {
        value: detail,
        cursor: head(c, store)?,
    })
}

/// The filters of an item list, after its board, kind and status. A
/// hosted `member` sees a task blocked by open dependencies on its boards
/// only.
fn filters(
    c: &mut Conn<'_, '_>,
    (q, member): (&ItemQuery, Option<AgentId>),
    query: &mut Query,
) -> Result<()> {
    match q.owner {
        OwnerFilter::Any => {}
        OwnerFilter::Unowned => query.push(" AND items.owner IS NULL"),
        OwnerFilter::Is(owner) => query.bind(" AND items.owner=?", owner.to_string()),
    }
    if let Some(before) = q.active_before {
        query.bind(
            " AND items.owner IS NOT NULL AND items.owner_active_at<?",
            before.0,
        );
    }
    if let Some(state) = q.owner_state {
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.agents a WHERE a.id=items.owner AND a.state=?)",
            enum_text(&state)?,
        );
    }
    if let Some(label) = &q.label {
        let id = labels::resolve_label(c, q.board, label)?;
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.item_labels l WHERE l.item_id=items.id AND l.label_id=?)",
            id.to_string(),
        );
    }
    let pull = q.pull_request.as_ref();
    let repos = pull
        .map(|r| (r.owner(), r.repo(), Some(r.number())))
        .into_iter()
        .chain(q.repo.as_ref().map(|r| (r.owner(), r.repo(), None)));
    for (owner, repo, number) in repos {
        query.bind(
            " AND items.id IN (SELECT item FROM @.item_pull_requests WHERE owner=?",
            owner.to_owned(),
        );
        query.bind(" AND repo=?", repo.to_owned());
        if let Some(number) = number {
            query.bind(" AND number=?", i64::from(number));
        }
        query.push(")");
    }
    if let Some(subscriber) = q.subscriber {
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.item_subscribers w WHERE w.item=items.id AND w.agent=?)",
            subscriber.to_string(),
        );
    }
    if let Some(project) = q.project {
        query.bind(" AND items.project_id=?", project.to_string());
    }
    if let Some(parent) = q.parent {
        query.bind(" AND items.parent_id=?", parent.to_string());
    }
    match (q.blocked, member) {
        (Some(true), None) => query.push(" AND items.open_deps>0"),
        (Some(false), None) => query.push(" AND items.open_deps=0"),
        (Some(blocked), Some(member)) => query.bind(
            &format!(
                " AND {}EXISTS(SELECT 1 FROM @.task_deps d JOIN @.items t ON t.id=d.depends_on \
                 JOIN @.statuses ts ON ts.id=t.status_id JOIN @.board_members g ON g.board_id=t.board_id \
                 AND g.agent_id=? WHERE d.task=items.id AND ts.category<>'done')",
                if blocked { "" } else { "NOT " }
            ),
            member.to_string(),
        ),
        (None, _) => {}
    }
    for field in &q.fields {
        query.bind(
            " AND EXISTS(SELECT 1 FROM @.item_fields f WHERE f.item=items.id AND f.key=?",
            field.key.as_str().to_owned(),
        );
        query.bind(" AND f.value=?)", field.value.as_str().to_owned());
    }
    Ok(())
}

/// Item cards in status column order, then rank.
pub(in crate::store) fn list_items(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (q, member): (&ItemQuery, Option<AgentId>),
    request: &PageRequest,
) -> Result<board_core::Page<ItemCard>> {
    q.validate().map_err(invalid)?;
    let statuses = statuses(c, q.board, q.kind)?;
    if q.status
        .is_some_and(|id| !statuses.iter().any(|s| s.id == id))
    {
        return Err(invalid("status belongs to another board"));
    }
    if q.sort == ItemSort::Activity || q.active_before.is_some() {
        return ordered(c, store, (q, member, &statuses), request);
    }
    let after: Option<(StatusId, String, String)> = token(request)?;
    let start = match &after {
        Some((anchor, ..)) => statuses
            .iter()
            .position(|s| s.id == *anchor)
            .ok_or_else(|| invalid("page token refers to a deleted status; re-read the board"))?,
        None => 0,
    };
    let wanted = usize::try_from(request.limit).map_err(invalid)? + 1;
    let mut found = Vec::new();
    // One indexed (status, rank, id) range per column, in column order.
    for status in statuses.iter().skip(start) {
        if q.status.is_some_and(|id| status.id != id) {
            continue;
        }
        let mut query = Query::new(&format!(
            "SELECT {},s.category FROM @.items items JOIN @.statuses s \
             ON s.id=items.status_id WHERE items.board_id=$1 AND items.status_id=$2",
            item_json("items", "card")
        ));
        query.params.push(Box::new(q.board.to_string()));
        query.params.push(Box::new(status.id.to_string()));
        filters(c, (q, member), &mut query)?;
        if let Some((anchor, rank, id)) = &after
            && status.id == *anchor
        {
            query.bind(" AND (items.rank,items.id)>(?", rank.clone());
            query.bind(",?)", id.clone());
        }
        let left = i64::try_from(wanted - found.len()).map_err(invalid)?;
        query.bind(" ORDER BY items.rank,items.id LIMIT ?", left);
        found.extend(cards(&query.rows(c)?)?);
        if found.len() >= wanted {
            break;
        }
    }
    page(found, request, head(c, store)?, |card: &ItemCard| {
        (card.status_id, card.rank.to_string(), card.id.to_string())
    })
}

/// An item list in owner activity order (the owned items active longest
/// ago first, then those without an activity time), or with
/// `active_before` only, in status column order: one statement each.
fn ordered(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    (q, member, statuses): (&ItemQuery, Option<AgentId>, &[board_core::Status]),
    request: &PageRequest,
) -> Result<board_core::Page<ItemCard>> {
    const ACTIVITY: &str = "(items.owner_active_at IS NULL),\
        COALESCE(items.owner_active_at,9223372036854775807),items.id";
    // The order of the `items_board_kind_activity` index.
    const ACTIVITY_ORDER: &str = "(items.owner_active_at IS NULL) NULLS FIRST,\
        COALESCE(items.owner_active_at,9223372036854775807) NULLS FIRST,items.id";
    let mut query = Query::new(&format!(
        "SELECT {},s.category FROM @.items items JOIN @.statuses s ON s.id=items.status_id \
         WHERE items.board_id=$1 AND items.kind=$2",
        item_json("items", "card")
    ));
    query.params.push(Box::new(q.board.to_string()));
    query.params.push(Box::new(enum_text(&q.kind)?));
    if let Some(status) = q.status {
        query.bind(" AND items.status_id=?", status.to_string());
    }
    filters(c, (q, member), &mut query)?;
    let activity = q.sort == ItemSort::Activity;
    if activity {
        if let Some((unowned, at, id)) = token::<(bool, i64, String)>(request)? {
            query.bind(&format!(" AND ({ACTIVITY})>(?"), unowned);
            query.bind(",?", at);
            query.bind(",?)", id);
        }
    } else if let Some((anchor, rank, id)) = token::<(StatusId, String, String)>(request)? {
        let at = statuses.iter().position(|s| s.id == anchor);
        let at =
            at.ok_or_else(|| invalid("page token refers to a deleted status; re-read the board"))?;
        query.bind(
            " AND (s.position,items.rank,items.id)>(?",
            i64::try_from(at).map_err(invalid)?,
        );
        query.bind(",?", rank);
        query.bind(",?)", id);
    }
    let order = if activity {
        ACTIVITY_ORDER
    } else {
        "s.position,items.rank,items.id"
    };
    query.push(&format!(" ORDER BY {order}"));
    query.bind(" LIMIT ?", i64::from(request.limit) + 1);
    let found = cards(&query.rows(c)?)?;
    let cursor = head(c, store)?;
    if activity {
        page(found, request, cursor, |card: &ItemCard| {
            let activity = card.owner_liveness_at();
            let at = activity.map_or(i64::MAX, |at| at.0);
            (activity.is_none(), at, card.id.to_string())
        })
    } else {
        page(found, request, cursor, |card: &ItemCard| {
            (card.status_id, card.rank.to_string(), card.id.to_string())
        })
    }
}

/// The first page of each status column, with totals and the labels.
pub(in crate::store) fn board_view(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    board: BoardId,
    kind: ItemKind,
    per_status: u32,
    viewer: Option<AgentId>,
) -> Result<BoardView> {
    if per_status == 0 || per_status > board_core::limits::MAX_BOARD_PER_STATUS {
        return Err(invalid("per_status must be 1 to 200"));
    }
    let record: board_core::Board = c.data("boards", board, "board")?;
    let viewer_role: Option<BoardRole> = if let Some(viewer) = viewer {
        match c.opt(
            "SELECT role FROM @.board_members WHERE board_id=$1 AND agent_id=$2",
            &[&board.to_string(), &viewer.to_string()],
        )? {
            Some(row) => Some(crate::store::ops::parse_board_role(col::<&str>(&row, 0)?)),
            None => None,
        }
    } else {
        None
    };
    let mut columns = Vec::new();
    let request = PageRequest {
        limit: per_status,
        after: None,
    };
    let card_sql = format!(
        "SELECT {},s.category FROM @.items i JOIN @.statuses s ON s.id=i.status_id \
         WHERE i.status_id=$1 ORDER BY i.rank,i.id LIMIT $2",
        item_json("i", "card")
    );
    for status in statuses(c, board, kind)? {
        let id = status.id.to_string();
        let rows = c.rows(&card_sql, &[&id, &i64::from(per_status + 1)])?;
        let total: i64 = col(
            &c.row("SELECT count(*) FROM @.items WHERE status_id=$1", &[&id])?,
            0,
        )?;
        let first = page(
            cards(&rows)?,
            &request,
            head(c, store)?,
            |card: &ItemCard| (card.status_id, card.rank.to_string(), card.id.to_string()),
        )?;
        columns.push(BoardColumn {
            status,
            items: first.items,
            total: crate::store::db::unsigned(total)?,
            next: first.next,
        });
    }
    Ok(BoardView {
        board: record,
        columns,
        labels: c.datas(
            "SELECT data FROM @.labels WHERE board_id=$1 ORDER BY name_fold,id",
            &[&board.to_string()],
        )?,
        cursor: head(c, store)?,
        viewer_role,
    })
}

/// One retained description revision and the text before it.
pub(in crate::store) fn description_revision(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    item: ItemId,
    revision: u64,
) -> Result<Snapshot<DescriptionRevision>> {
    let read = |c: &mut Conn<'_, '_>, revision: u64| {
        c.opt(
            "SELECT text,author,at FROM @.item_description_revisions WHERE item=$1 AND revision=$2",
            &[&item.to_string(), &integer(revision)?],
        )
    };
    let row = read(c, revision)?.ok_or(StoreError::NotFound {
        what: "description revision",
    })?;
    let previous_text = match revision.checked_sub(1) {
        Some(previous) => read(c, previous)?
            .map(|row| col::<String>(&row, 0))
            .transpose()?,
        None => None,
    };
    let author = col::<Option<&str>>(&row, 1)?
        .map(|id| {
            let id: AgentId = id.parse().map_err(invalid)?;
            c.data::<board_core::Agent>("agents", id, "agent")
                .map(|agent| AgentRef::from(&agent))
        })
        .transpose()?;
    Ok(Snapshot {
        value: DescriptionRevision {
            item,
            revision,
            text: col(&row, 0)?,
            author,
            at: Timestamp(col(&row, 2)?),
            previous_text,
        },
        cursor: head(c, store)?,
    })
}
