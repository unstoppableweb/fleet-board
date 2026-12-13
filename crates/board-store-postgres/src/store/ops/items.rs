//! PostgreSQL item operations, as in the SQLite store: the stored rows,
//! their events and the helpers that reads, writes, moves and ownership
//! changes share. Inbox notices of item events come with the inbox.

mod owners;
mod read;
mod write;

pub(in crate::store) use owners::{
    claim_item, claim_next_task, heartbeat_item, move_item, release_item, release_owned_items,
    set_owner,
};
pub(in crate::store) use read::{
    board_view, description_revision, item_snapshot, list_items, resolve_item,
};
pub(in crate::store) use write::{
    create_item, purge_description_revisions, replay_item_key, update_item,
};

use std::sync::Arc;

use board_core::{
    AgentId, AgentRef, Board, BoardId, ConflictReason, EventBody, Fingerprint, ItemBoard, ItemCard,
    ItemChange, ItemDetail, ItemId, ItemSnapshot, MovePolicy, Rank, Status, StatusCategory,
    StatusId, StatusRole, SubscriptionLevel,
    input::{Position, Precondition},
};
use board_store::StoreError;
use postgres::types::ToSql;

use super::{Conn, Mutation, Result};
use crate::store::db::{col, decode, encode, enum_text, integer, invalid, json_error};

type Bound = Vec<Box<dyn ToSql + Sync + Send>>;

/// A statement built from clauses that bind one value each (`?`).
#[derive(Default)]
struct Query {
    sql: String,
    params: Bound,
}

impl Query {
    fn new(sql: &str) -> Self {
        Self {
            sql: sql.to_owned(),
            params: Vec::new(),
        }
    }
    fn push(&mut self, clause: &str) {
        self.sql.push_str(clause);
    }
    fn bind(&mut self, clause: &str, value: impl ToSql + Sync + Send + 'static) {
        self.params.push(Box::new(value));
        let at = format!("${}", self.params.len());
        self.sql.push_str(&clause.replacen('?', &at, 1));
    }
    fn rows(&self, c: &mut Conn<'_, '_>) -> Result<Vec<postgres::Row>> {
        let params: Vec<&(dyn ToSql + Sync)> = self.params.iter().map(|p| &**p as _).collect();
        c.rows(&self.sql, &params)
    }
}

/// Cards from rows of `card` and the status category.
fn cards(rows: &[postgres::Row]) -> Result<Vec<ItemCard>> {
    rows.iter()
        .map(|row| {
            let mut card: ItemCard = decode(col(row, 0)?)?;
            let category = serde_json::Value::String(col(row, 1)?);
            card.status_category = Some(serde_json::from_value(category).map_err(json_error)?);
            Ok(card)
        })
        .collect()
}

fn status(c: &mut Conn<'_, '_>, id: StatusId) -> Result<Status> {
    c.data("statuses", id, "status")
}

fn is_open(c: &mut Conn<'_, '_>, id: StatusId) -> Result<bool> {
    Ok(status(c, id)?.category != StatusCategory::Done)
}

fn project(c: &mut Conn<'_, '_>, card: &mut ItemCard) -> Result<()> {
    card.status_category = Some(status(c, card.status_id)?.category);
    Ok(())
}

/// The stored detail of `id` with its status category.
fn load(c: &mut Conn<'_, '_>, id: ItemId, what: &'static str) -> Result<ItemDetail> {
    let mut detail: ItemDetail = c.data("items", id, what)?;
    project(c, &mut detail.card)?;
    Ok(detail)
}

/// The item's subscriptions, in agent order.
fn subscribers(c: &mut Conn<'_, '_>, item: ItemId) -> Result<Vec<board_core::SubscriptionRef>> {
    c.rows(
        "SELECT a.data,s.level FROM @.item_subscribers s JOIN @.agents a ON a.id=s.agent \
         WHERE s.item=$1 ORDER BY s.agent",
        &[&item.to_string()],
    )?
    .iter()
    .map(|row| {
        let agent: board_core::Agent = decode(col(row, 0)?)?;
        Ok(board_core::SubscriptionRef {
            agent: AgentRef::from(&agent),
            level: serde_json::from_value(serde_json::Value::String(col(row, 1)?))
                .map_err(crate::store::db::json_error)?,
        })
    })
    .collect()
}

// The child tables of an item: `table(item_column,columns) SELECT ...`,
// with the item id as `$1` and one array per column.
const LABELS: &str = "item_labels(item_id,label_id) SELECT $1,unnest($2::text[])";
const PULL_REQUESTS: &str = "item_pull_requests(item,owner,repo,number) \
    SELECT $1,* FROM unnest($2::text[],$3::text[],$4::int8[])";
const SUBSCRIBERS: &str =
    "item_subscribers(item,agent,level) SELECT $1,* FROM unnest($2::text[],$3::text[])";
const LINKS: &str = "item_links(item_id,position,data,kind,target) SELECT $1,o-1,d,k,t \
    FROM unnest($2::text[],$3::text[],$4::text[]) WITH ORDINALITY AS u(d,k,t,o)";
const FIELDS: &str = "item_fields(item,key,value) SELECT $1,* FROM unnest($2::text[],$3::text[])";

/// Replaces an item's rows of one child table (see [`LABELS`]).
fn replace(c: &mut Conn<'_, '_>, spec: &str, params: crate::store::db::Params<'_>) -> Result<()> {
    let (name, columns) = spec.split_once('(').unwrap_or((spec, ""));
    let item = columns.split(',').next().unwrap_or_default();
    c.exec(
        &format!("DELETE FROM @.{name} WHERE {item}=$1"),
        &params[..1],
    )?;
    c.exec(&format!("INSERT INTO @.{spec}"), params)?;
    Ok(())
}

/// Writes an item row and its label, pull request, subscriber, link and
/// field rows. Mentions, dependencies and relations stay in their tables.
fn save(c: &mut Conn<'_, '_>, t: &ItemDetail, fingerprint: Option<&Fingerprint>) -> Result<()> {
    let k = &t.card;
    board_core::field::validate_fields(&k.fields).map_err(invalid)?;
    let mut stored = t.clone();
    stored.card.status_category = None;
    stored.mentions.clear();
    stored.dependencies.clear();
    stored.dependents.clear();
    stored.relations = board_core::ItemRelations::default();
    let id = k.id.to_string();
    let opt = |v: Option<u64>| v.map(integer).transpose();
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &id, &k.board_id.to_string(), &enum_text(&k.kind)?, &k.status_id.to_string(), &integer(k.number)?,
        &k.key.as_ref().map(board_core::ItemKey::as_str), &fingerprint.map(ToString::to_string), &k.title.as_str(),
        &t.description.as_str(), &k.owner.as_ref().map(|o| o.id.to_string()), &k.waiting_on.as_ref().map(|a| a.id.to_string()),
        &k.waiting_by.as_ref().map(|a| a.id.to_string()), &k.waiting_question.as_deref(), &k.waiting_since.map(|at| at.0),
        &k.priority.level(), &k.estimate.map(|e| i64::from(e.points())), &k.due.map(|d| d.to_string()), &k.rank.as_str(),
        &k.project_id.map(|v| v.to_string()), &k.parent_id.map(|v| v.to_string()), &integer(k.version)?,
        &integer(k.comment_count)?, &integer(k.attachment_count)?, &opt(k.child_count)?, &opt(k.open_child_count)?,
        &integer(k.open_deps.unwrap_or(0))?, &integer(k.dep_count.unwrap_or(0))?, &opt(k.task_count)?,
        &opt(k.open_task_count)?, &k.created_by.id.to_string(), &k.created_by.name.as_str(), &k.created_at.0,
        &k.updated_at.0, &k.status_changed_at.0, &k.claimed_at.map(|v| v.0), &k.owner_active_at.map(|v| v.0),
        &k.completed_at.map(|v| v.0), &encode(&stored.card)?, &encode(&stored)?,
    ];
    c.exec(
        "INSERT INTO @.items(id,board_id,kind,status_id,number,key,key_fingerprint,title,description,owner,\
         waiting_on,waiting_by,waiting_question,waiting_since,priority,estimate,due,rank,project_id,parent_id,\
         version,comment_count,attachment_count,child_count,open_child_count,open_deps,dep_count,task_count,\
         open_task_count,created_by,created_by_name,created_at,updated_at,status_changed_at,claimed_at,\
         owner_active_at,completed_at,card,data) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,\
         $16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,$32,$33,$34,$35,$36,$37,$38,$39) \
         ON CONFLICT(id) DO UPDATE SET status_id=excluded.status_id,title=excluded.title,\
         description=excluded.description,owner=excluded.owner,waiting_on=excluded.waiting_on,\
         waiting_by=excluded.waiting_by,waiting_question=excluded.waiting_question,\
         waiting_since=excluded.waiting_since,priority=excluded.priority,estimate=excluded.estimate,\
         due=excluded.due,rank=excluded.rank,project_id=excluded.project_id,parent_id=excluded.parent_id,\
         version=excluded.version,comment_count=excluded.comment_count,\
         attachment_count=excluded.attachment_count,child_count=excluded.child_count,\
         open_child_count=excluded.open_child_count,open_deps=excluded.open_deps,dep_count=excluded.dep_count,\
         task_count=excluded.task_count,open_task_count=excluded.open_task_count,updated_at=excluded.updated_at,\
         status_changed_at=excluded.status_changed_at,claimed_at=excluded.claimed_at,\
         owner_active_at=excluded.owner_active_at,completed_at=excluded.completed_at,card=excluded.card,\
         data=excluded.data",
        params,
    )?;
    let texts = |values: &mut dyn Iterator<Item = String>| values.collect::<Vec<_>>();
    let labels = texts(&mut k.labels.iter().map(ToString::to_string));
    replace(c, LABELS, &[&id, &labels])?;
    let prs = &k.pull_requests;
    let owners = texts(&mut prs.iter().map(|r| r.owner().to_owned()));
    let repos = texts(&mut prs.iter().map(|r| r.repo().to_owned()));
    let numbers: Vec<i64> = prs.iter().map(|r| i64::from(r.number())).collect();
    replace(c, PULL_REQUESTS, &[&id, &owners, &repos, &numbers])?;
    let level = |agent: &AgentId| {
        let found = t.subscribers.iter().find(|s| s.agent.id == *agent);
        enum_text(&found.map_or_else(SubscriptionLevel::default, |s| s.level))
    };
    let levels = k
        .subscriber_ids
        .iter()
        .map(level)
        .collect::<Result<Vec<_>>>()?;
    let agents = texts(&mut k.subscriber_ids.iter().map(ToString::to_string));
    replace(c, SUBSCRIBERS, &[&id, &agents, &levels])?;
    let links = t.links.iter().map(encode).collect::<Result<Vec<_>>>()?;
    let kinds = texts(&mut t.links.iter().map(|l| l.kind.as_str().to_owned()));
    let targets = texts(&mut t.links.iter().map(|l| l.target.as_str().to_owned()));
    replace(c, LINKS, &[&id, &links, &kinds, &targets])?;
    let keys = texts(&mut k.fields.keys().map(|v| v.as_str().to_owned()));
    let values = texts(&mut k.fields.values().map(|v| v.as_str().to_owned()));
    replace(c, FIELDS, &[&id, &keys, &values])?;
    Ok(())
}

pub(super) fn precondition(item: &ItemCard, pre: Precondition) -> Result<()> {
    if pre.if_version.is_some_and(|v| v != item.version) {
        return Err(StoreError::Conflict(ConflictReason::VersionMismatch {
            current_version: item.version,
        }));
    }
    if pre.if_status.is_some_and(|v| v != item.status_id) {
        return Err(StoreError::Conflict(ConflictReason::StatusMismatch {
            current_status: item.status_id,
        }));
    }
    if let Some(expected) = pre.if_owner
        && item.owner.as_ref().map(|owner| owner.id) != expected
    {
        return Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: item.owner.clone(),
        }));
    }
    Ok(())
}

/// The actor's membership of the item's board. A hosted outsider sees no
/// board (the write's error mapping then hides the item).
fn member(m: &mut Mutation<'_, '_>, board: BoardId, what: &'static str) -> Result<()> {
    super::member(m, board).map_err(|error| match error {
        StoreError::NotFound { .. } | StoreError::Conflict(ConflictReason::NotAMember { .. })
            if m.admin_grants_only && !m.ctx.actor.is_local_admin() =>
        {
            StoreError::NotFound { what }
        }
        error => error,
    })
}

/// Under the owner move policy only the owner, an admin or the local
/// administrator moves an owned item.
fn move_policy(m: &mut Mutation<'_, '_>, item: &ItemCard, unowned_claim: bool) -> Result<()> {
    let board: Board = m.c.data("boards", item.board_id, "board")?;
    if board.move_policy != MovePolicy::Owner
        || (unowned_claim && item.owner.is_none())
        || m.ctx.actor.is_local_admin()
        || item
            .owner
            .as_ref()
            .is_some_and(|o| Some(o.id) == m.ctx.actor.id())
        || super::require_admin(m, item.board_id).is_ok()
    {
        return Ok(());
    }
    Err(StoreError::Conflict(ConflictReason::OwnerOnly {
        owner: item.owner.clone(),
    }))
}

/// An active agent, refused when it is not.
fn active_agent(c: &mut Conn<'_, '_>, id: AgentId) -> Result<AgentRef> {
    let agent: board_core::Agent = c.data("agents", id, "agent")?;
    if agent.state != board_core::AgentState::Active {
        return Err(invalid(
            "owners, subscribers and waited-on agents must be active",
        ));
    }
    Ok(AgentRef::from(&agent))
}

/// The status `id` of the board and kind, or the first of `fallback`.
fn target(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    kind: board_core::ItemKind,
    id: Option<StatusId>,
    fallback: StatusCategory,
) -> Result<Status> {
    let statuses = super::statuses(c, board, kind)?;
    if let Some(id) = id {
        return statuses
            .into_iter()
            .find(|s| s.id == id)
            .ok_or_else(|| invalid("status must belong to the board"));
    }
    statuses
        .into_iter()
        .find(|s| s.category == fallback)
        .ok_or_else(|| {
            invalid(format!(
                "board has no {} status; specify to_status",
                fallback.as_str()
            ))
        })
}

/// A task enters a Duplicate status only through `mark_duplicate`.
fn guard_duplicate(item: &ItemCard, current: StatusId, to: &Status) -> Result<()> {
    if item.kind == board_core::ItemKind::Task
        && to.role == Some(StatusRole::Duplicate)
        && to.id != current
    {
        return Err(StoreError::Conflict(
            ConflictReason::MarkDuplicateRequired { status: to.id },
        ));
    }
    Ok(())
}

/// The status change of a transition, or `None` within one status.
fn status_change(
    c: &mut Conn<'_, '_>,
    from: StatusId,
    to: StatusId,
) -> Result<Option<Vec<ItemChange>>> {
    if from == to {
        return Ok(None);
    }
    let snapshot = |status: Status| board_core::StatusSnapshot {
        id: status.id,
        name: status.name,
        category: status.category,
    };
    let (from, to) = (
        snapshot(self::status(c, from)?),
        snapshot(self::status(c, to)?),
    );
    Ok(Some(vec![ItemChange::Status { from, to }]))
}

/// A snapshot of `id`, with its board when that is not `board`.
fn snapshot(c: &mut Conn<'_, '_>, id: ItemId, board: BoardId) -> Result<ItemSnapshot> {
    let item: ItemDetail = c.data("items", id, "item")?;
    let board = if item.card.board_id == board {
        None
    } else {
        let board: Board = c.data("boards", item.card.board_id, "board")?;
        Some(ItemBoard {
            id: board.id,
            slug: board.slug,
        })
    };
    let (number, title) = (item.card.number, item.card.title);
    Ok(ItemSnapshot {
        id,
        number,
        title,
        board,
    })
}

fn label_snapshot(
    c: &mut Conn<'_, '_>,
    id: board_core::LabelId,
) -> Result<board_core::LabelSnapshot> {
    let label: board_core::Label = c.data("labels", id, "label")?;
    let (name, color) = (label.name, label.color);
    Ok(board_core::LabelSnapshot { id, name, color })
}

/// Appends an item event in this transaction. The row names the item and
/// its project when it is written: the runtime role only appends events.
fn emit(m: &mut Mutation<'_, '_>, board: BoardId, item: ItemId, body: EventBody) -> Result<()> {
    #[rustfmt::skip]
    let from_project = match &body {
        EventBody::ItemUpdated { changes: Some(changes), .. } => changes.iter().find_map(|change| {
            let ItemChange::ProjectId { from: Some(from), .. } = change else { return None };
            Some(from.id.to_string())
        }),
        _ => None,
    };
    let mut json = serde_json::to_value(body).map_err(json_error)?;
    board_core::strip_agent_presence(&mut json);
    let body: EventBody = serde_json::from_value(json.clone()).map_err(json_error)?;
    let (actor, surface) = (m.ctx.actor.id(), m.ctx.stored_surface());
    let via = m.ctx.actor.is_on_behalf_of();
    let via = via.then_some(board_core::EventVia::LocalAdmin);
    let tag = board_core::EventTag(rand::random());
    #[rustfmt::skip]
    let params: crate::store::db::Params<'_> = &[
        &i64::from(tag.0), &m.ctx.now.0, &board.to_string(), &item.to_string(), &from_project,
        &actor.map(|a| a.to_string()), &m.ctx.actor.name(), &via.as_ref().map(enum_text).transpose()?,
        &surface.map(board_core::Surface::as_str), &body.kind().as_str(), &encode(&json["data"])?,
    ];
    // The next seq, the item's project and the actor's parent, read under
    // the workspace write lock.
    let row = m.c.row(
        "INSERT INTO @.events(seq,tag,at,board_id,item_id,project_id,from_project_id,actor,actor_name,\
         actor_parent,via,surface,kind,data) SELECT COALESCE(MAX(e.seq),0)+1,$1,$2,$3,$4,\
         (SELECT project_id FROM @.items WHERE id=$4),$5,$6,$7,(SELECT parent FROM @.agents WHERE id=$6),\
         $8,$9,$10,$11 FROM @.events e RETURNING seq,actor_parent",
        params,
    )?;
    let (seq, actor_parent): (i64, Option<String>) = (col(&row, 0)?, col(&row, 1)?);
    m.events.push(Arc::new(board_core::Event {
        seq: board_core::Seq(crate::store::db::unsigned(seq)?),
        tag,
        at: m.ctx.now,
        actor,
        actor_name: m.ctx.actor.name().to_owned(),
        actor_parent: actor_parent
            .map(|p| p.parse().map_err(invalid))
            .transpose()?,
        via,
        board: Some(board),
        item: Some(item),
        body,
        surface,
        redacted: false,
    }));
    Ok(())
}

/// Moves the child counters of a parent task or the task counters of a
/// project, and records them.
fn counter(m: &mut Mutation<'_, '_>, id: ItemId, delta: i64, open: i64) -> Result<()> {
    if delta == 0 && open == 0 {
        return Ok(());
    }
    let task = matches!(id, ItemId::Task(_));
    let what = if task { "parent item" } else { "project" };
    let mut item: ItemDetail = m.c.data("items", id, what)?;
    let card = &mut item.card;
    let (count, opened) = if task {
        (&mut card.child_count, &mut card.open_child_count)
    } else {
        (&mut card.task_count, &mut card.open_task_count)
    };
    for (value, delta) in [(count, delta), (opened, open)] {
        let next = value.unwrap_or(0).checked_add_signed(delta);
        *value = Some(next.ok_or_else(|| StoreError::Internal(format!("invalid {what} counter")))?);
    }
    save(&mut m.c, &item, None)?;
    let card = &item.card;
    #[rustfmt::skip]
    let body = EventBody::ItemCounters {
        item_id: id, comment_count: card.comment_count, child_count: card.child_count.filter(|_| task),
        open_child_count: card.open_child_count.filter(|_| task), task_count: card.task_count,
        open_task_count: card.open_task_count,
    };
    emit(m, card.board_id, id, body)
}

/// The parent and project counters of an item that joins (`1`) or leaves
/// (`-1`) them, or (`0`) changes only its open state by `open`.
fn counters(m: &mut Mutation<'_, '_>, card: &ItemCard, delta: i64, open: i64) -> Result<()> {
    if let Some(project) = card.project_id {
        counter(m, project.into(), delta, open)?;
    }
    if let Some(parent) = card.parent_id {
        counter(m, parent.into(), delta, open)?;
    }
    Ok(())
}

/// The owner's own write refreshes its activity time.
fn refresh_activity(m: &Mutation<'_, '_>, card: &mut ItemCard) -> Option<AgentRef> {
    let owner = card.owner.as_ref()?;
    if Some(owner.id) != m.ctx.actor.id() {
        return None;
    }
    card.owner_active_at = Some(board_core::Timestamp(
        card.owner_active_at
            .map_or(m.ctx.now.0, |old| old.0.max(m.ctx.now.0)),
    ));
    Some(owner.clone())
}

/// A new version of the item, saved.
fn changed(m: &mut Mutation<'_, '_>, t: &mut ItemDetail, activity: bool) -> Result<()> {
    if activity {
        refresh_activity(m, &mut t.card);
    }
    t.card.version += 1;
    t.card.updated_at = m.ctx.now;
    project(&mut m.c, &mut t.card)?;
    save(&mut m.c, t, None)
}

/// The nearest card in the column before (`descending`) or after `bound`.
fn neighbor(
    c: &mut Conn<'_, '_>,
    status: StatusId,
    excluded: &str,
    bound: Option<&ItemCard>,
    descending: bool,
) -> Result<Option<ItemCard>> {
    let (op, order) = if descending { ("<", "DESC") } else { (">", "") };
    let bound = bound.map(|card| (card.rank.as_str(), card.id.to_string()));
    let (rank, id) = (
        bound.as_ref().map(|b| b.0),
        bound.as_ref().map(|b| b.1.as_str()),
    );
    let sql = format!(
        "SELECT card FROM @.items WHERE status_id=$1 AND id<>$2 \
         AND ($3::text IS NULL OR (rank,id){op}($3,$4)) ORDER BY rank {order},id {order} LIMIT 1"
    );
    c.opt(&sql, &[&status.to_string(), &excluded, &rank, &id])?
        .map(|row| decode(col(&row, 0)?))
        .transpose()
}

/// The rank of a new or moved item at `position` in the column. A rank that
/// grows too long spaces the whole column again first.
fn rank(
    m: &mut Mutation<'_, '_>,
    board: BoardId,
    status: StatusId,
    position: Position,
    old: Option<&ItemCard>,
) -> Result<Rank> {
    let excluded = old.map_or(String::new(), |t| t.id.to_string());
    if matches!(position, Position::Before(id) | Position::After(id) if Some(id) == old.map(|t| t.id))
    {
        return old
            .filter(|t| t.status_id == status)
            .map(|t| t.rank.clone())
            .ok_or_else(|| invalid("position item is in another column"));
    }
    let (before, after) = match position {
        Position::Top => (None, neighbor(&mut m.c, status, &excluded, None, false)?),
        Position::Bottom => (neighbor(&mut m.c, status, &excluded, None, true)?, None),
        Position::Before(id) | Position::After(id) => {
            let t: ItemDetail = m.c.data("items", id, "position item")?;
            if t.card.status_id != status {
                return Err(invalid("position item is in another column"));
            }
            if matches!(position, Position::Before(_)) {
                let before = neighbor(&mut m.c, status, &excluded, Some(&t.card), true)?;
                (before, Some(t.card))
            } else {
                let after = neighbor(&mut m.c, status, &excluded, Some(&t.card), false)?;
                (Some(t.card), after)
            }
        }
    };
    if let Some(old) = old
        && old.status_id == status
        && before.as_ref().is_none_or(|b| b.rank < old.rank)
        && after.as_ref().is_none_or(|a| old.rank < a.rank)
    {
        return Ok(old.rank.clone());
    }
    let value = Rank::between(
        before.as_ref().map(|t| &t.rank),
        after.as_ref().map(|t| &t.rank),
    )
    .map_err(invalid)?;
    if value.len() <= board_core::limits::MAX_RANK_LEN {
        return Ok(value);
    }
    let mut items: Vec<ItemDetail> = m.c.datas(
        "SELECT data FROM @.items WHERE status_id=$1 ORDER BY rank,id",
        &[&status.to_string()],
    )?;
    let spaced = Rank::spaced(items.len()).map_err(invalid)?;
    let (mut ids, mut ranks, mut cards, mut details) = (vec![], vec![], vec![], vec![]);
    for (item, rank) in items.iter_mut().zip(spaced) {
        ranks.push(rank.as_str().to_owned());
        item.card.rank = rank;
        ids.push(item.card.id.to_string());
        cards.push(encode(&item.card)?);
        details.push(encode(&*item)?);
    }
    // One statement for the column: the rank and its two stored copies
    // change, and the child rows of each item stay as they are.
    m.c.exec(
        "UPDATE @.items i SET rank=u.r,card=u.c,data=u.d FROM \
         unnest($1::text[],$2::text[],$3::text[],$4::text[]) AS u(id,r,c,d) WHERE i.id=u.id",
        &[&ids, &ranks, &cards, &details],
    )?;
    m.emit(Some(board), EventBody::ColumnReranked { status_id: status })?;
    let refreshed = old
        .map(|t| m.c.data::<ItemDetail>("items", t.id, "item"))
        .transpose()?;
    rank(
        m,
        board,
        status,
        position,
        refreshed.as_ref().map(|t| &t.card),
    )
}

/// Puts the item at `position` in `status`, with its counters and times.
fn relocate(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    status: &Status,
    position: Position,
) -> Result<()> {
    t.card.rank = rank(m, t.card.board_id, status.id, position, Some(&t.card))?;
    if t.card.status_id != status.id {
        let open = i64::from(status.category != StatusCategory::Done)
            - i64::from(is_open(&mut m.c, t.card.status_id)?);
        counters(m, &t.card, 0, open)?;
        t.card.status_id = status.id;
        t.card.status_changed_at = m.ctx.now;
        t.card.completed_at = (status.category == StatusCategory::Done).then_some(m.ctx.now);
    }
    Ok(())
}

/// Moves the item into a status of its board (`id`, else the first of
/// `fallback`). With a `position` it is placed even in its own column;
/// without one only a new column moves it, to the bottom.
fn enter(
    m: &mut Mutation<'_, '_>,
    t: &mut ItemDetail,
    id: Option<StatusId>,
    fallback: StatusCategory,
    position: Option<Position>,
) -> Result<()> {
    let card = &t.card;
    let status = target(&mut m.c, card.board_id, card.kind, id, fallback)?;
    guard_duplicate(card, card.status_id, &status)?;
    if position.is_none() && status.id == card.status_id {
        return Ok(());
    }
    if is_open(&mut m.c, card.status_id)? != (status.category != StatusCategory::Done) {
        require_unlinked(&mut m.c, card.id)?;
    }
    relocate(m, t, &status, position.unwrap_or(Position::Bottom))
}

/// Item writes that need tables of a later change of this backend refuse
/// the rows that those tables hold.
fn require_unlinked(c: &mut Conn<'_, '_>, id: ItemId) -> Result<()> {
    if c.flag(
        "SELECT EXISTS(SELECT 1 FROM @.task_deps WHERE task=$1 OR depends_on=$1) \
         OR EXISTS(SELECT 1 FROM @.item_relations WHERE a=$1 OR b=$1)",
        &[&id.to_string()],
    )? {
        return Err(crate::store::db::deferred(
            "item dependencies and relations",
        ));
    }
    Ok(())
}
